#![cfg(unix)]

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::process::Command;

use codepursuit::{Product, ProductConfig, serve_headless_with_local_approvals};
use codepursuit_platform::ProcessCancellation;

#[path = "support/scripted_tools.rs"]
#[allow(dead_code)] // This fixture uses the fixed Provider, not its CLI helper.
mod scripted_tools;

const TEST_NAME: &str = "headless_managed_preview_owner_eof_and_reopen_contract";
const WORKER: &str = "CODEPURSUIT_N25_PROCESS_WORKER";
const RUN_ROOT: &str = "CODEPURSUIT_N25_PROCESS_RUN_ROOT";
const SCENARIO: &str = "CODEPURSUIT_N25_PROCESS_SCENARIO";
const CREDENTIAL: &str = "CODEPURSUIT_N25_PROCESS_CREDENTIAL";

/// A Python parent drives this exact test executable over stdin/stdout. The
/// worker uses public Product + Headless with ScriptedProvider. The separate
/// `codepursuit` product binary is used only by the parent for owner-lock and reopen
/// checks; it never dispatches a Provider request.
#[test]
fn headless_managed_preview_owner_eof_and_reopen_contract() {
    if env::var_os(WORKER).is_some() {
        run_worker();
        return;
    }

    let status = Command::new("python3")
        .arg(format!(
            "{}/tests/support/n25_editor_process.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        // Fixture worker is the Rust integration test executable; the actual
        // product binary is passed separately for lock/reopen observations.
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .arg(env!("CARGO_MANIFEST_DIR"))
        .arg(env::current_exe().expect("test executable path"))
        .arg(TEST_NAME)
        .status()
        .expect("Python Headless process driver must be available");
    assert!(
        status.success(),
        "N25 Headless editor process contract failed"
    );
}

fn run_worker() {
    let root = PathBuf::from(env::var_os(RUN_ROOT).expect("parent supplies case root"));
    let scenario = env::var(SCENARIO).expect("parent selects a scenario");
    assert!(root.is_dir(), "parent creates the isolated case root");
    assert!(
        env::var_os(CREDENTIAL).is_some(),
        "explicit fake credential is set"
    );

    let workspace = root.join("workspace");
    let database = root.join("data/session.db");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let session_id = format!("n25-editor-{scenario}-session");
    let workspace_id = format!("n25-editor-{scenario}-workspace");
    let config_path = root.join("config.json");
    let config_json = serde_json::json!({
        "schema_version": 2,
        "database_path": database,
        "workspace_root": workspace,
        "session_id": session_id,
        "workspace_id": workspace_id,
        "provider": {
            "kind": "openai",
            "origin": "https://127.0.0.1:1",
            "base_path": "/v1",
            "destination_fingerprint": "n25-editor-local-no-dispatch-v1",
            "api_revision": "responses-v1",
            "model": "fixture-model",
            "transport_options_fingerprint": "n25-editor-scripted-provider-v1",
            "credential_env": CREDENTIAL
        },
        "builtin_policy": "coding",
        "approval_policy": "interactive",
        "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": 4102444800000u64}
    });
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config_json).unwrap(),
    )
    .unwrap();

    let config = ProductConfig::from_json(&config_json.to_string()).unwrap();
    let mut product =
        Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    let (runtime, _, _) = product.parts_mut();
    let mut provider = scripted_provider();
    let mut output = std::io::stdout();
    // libtest prints its `test …` status prefix before invoking this body.
    // End that expected harness line before Headless emits JSONL.
    output.write_all(b"\n").unwrap();
    output.flush().unwrap();
    serve_headless_with_local_approvals(
        runtime,
        &mut provider,
        BufReader::new(std::io::stdin()),
        &mut output,
    )
    .unwrap();
    output.flush().unwrap();

    match scenario.as_str() {
        "complete" => {
            assert_eq!(
                provider.requests.len(),
                6,
                "the scripted Tool cycle and same-owner follow-up run"
            );
            assert_eq!(provider.calls.len(), 0);
            assert_eq!(
                fs::read(workspace.join("a.txt")).unwrap(),
                "第二版内容\n".as_bytes()
            );
            assert!(!workspace.join("denied.txt").exists());
            assert_eq!(
                runtime.projection().current_turn().unwrap().terminal(),
                Some(codepursuit_core::TurnTerminalState::Committed)
            );
        }
        "pending" => {
            assert_eq!(
                provider.requests.len(),
                1,
                "EOF does not dispatch another request"
            );
            assert_eq!(provider.calls.len(), 3);
            assert!(!workspace.join("a.txt").exists());
            let turn = runtime.projection().current_turn().unwrap();
            assert_eq!(turn.lifecycle(), codepursuit_core::TurnLifecycle::Active);
            assert!(runtime_snapshot_has_pending_approval(runtime));
        }
        other => panic!("unknown N25 process scenario {other}"),
    }
}

fn scripted_provider() -> scripted_tools::ScriptedProvider {
    use codepursuit::{USER_ASK_OPERATION, WORKSPACE_PATCH_OPERATION, WORKSPACE_WRITE_OPERATION};

    scripted_tools::ScriptedProvider {
        calls: VecDeque::from([
            (
                WORKSPACE_WRITE_OPERATION,
                serde_json::json!({
                    "schema_version": 1,
                    "path": "a.txt",
                    "content": "第一版内容\n"
                }),
            ),
            (
                WORKSPACE_PATCH_OPERATION,
                serde_json::json!({
                    "schema_version": 1,
                    "path": "a.txt",
                    "edits": [{"old_text": "第一版内容", "new_text": "第二版内容"}]
                }),
            ),
            (
                WORKSPACE_WRITE_OPERATION,
                serde_json::json!({
                    "schema_version": 1,
                    "path": "denied.txt",
                    "content": "must not be written\n"
                }),
            ),
            (
                USER_ASK_OPERATION,
                serde_json::json!({
                    "schema_version": 1,
                    "question": "确认这份中文变更说明？",
                    "choices": ["确认内容", "暂不确认"]
                }),
            ),
        ]),
        final_text: Some("已完成：a.txt 已更新，denied.txt 未创建。"),
        ..Default::default()
    }
}

fn runtime_snapshot_has_pending_approval(runtime: &codepursuit::SessionRuntime) -> bool {
    runtime
        .projection()
        .current_attempt()
        .is_some_and(|attempt| {
            attempt.tool_calls().iter().any(|tool| {
                tool.approval()
                    .is_some_and(|approval| approval.decision().is_none())
            })
        })
}
