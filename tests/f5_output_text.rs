//! Follow the cursors shown to the user and to the model without rerunning the check.
#![cfg(target_os = "linux")]

#[path = "support/scripted_tools.rs"]
#[allow(dead_code)]
mod scripted_tools;

use codepursuit::{
    BuiltinToolPolicy, CliOptions, PROCESS_OUTPUT_READ_OPERATION, PROCESS_RUN_OPERATION,
    PROCESS_TASK_OUTPUT_OPERATION, PROCESS_TASK_STATUS_OPERATION, RunExit, SessionApproval,
    SessionRuntime, WorkspaceInstructionPolicy, serve_cli,
};
use codepursuit_core::{
    AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
    ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
};
use codepursuit_protocol::{EffectOutcome, SessionId, WorkspaceId};
use codepursuit_storage::SessionDescriptor;
use scripted_tools::{ScriptedProvider, outcome_texts};
use serde_json::{Value, json};
use std::{fs, io::Cursor, path::Path};

fn session(root: &Path) -> SessionRuntime {
    let target = ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination-v1")
            .unwrap(),
        AccountProfileIdentity::profile("fixture-profile").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport-v1").unwrap(),
    );
    let db = root.join("session.db");
    let open = if db.exists() {
        SessionRuntime::open
    } else {
        SessionRuntime::create
    };
    open(
        db,
        root.join("workspace"),
        SessionId::new("f5").unwrap(),
        WorkspaceId::new("workspace").unwrap(),
        &SessionDescriptor::new(target, r#"{"mode":"coding"}"#).unwrap(),
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap()
}

fn cli(
    runtime: &mut SessionRuntime,
    provider: &mut impl codepursuit::CancellableProviderPort,
    command: Option<&str>,
) -> String {
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(command.map_or_else(String::new, |s| format!("{s}\n/exit\n"))),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            attachments: vec![],
            prompt: command.is_none().then(|| "Check the diagnostic".to_owned()),
            interactive: command.is_some(),
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .unwrap();
    let diagnostics = String::from_utf8(diagnostics).unwrap();
    assert_eq!(exit, RunExit::Success, "{diagnostics}");
    diagnostics
}

fn tool(runtime: &mut SessionRuntime, name: &'static str, args: Value) -> Value {
    let mut provider = ScriptedProvider::default();
    provider.calls.push_back((name, args));
    let launch = name == PROCESS_RUN_OPERATION;
    let diagnostics = cli(runtime, &mut provider, None);
    let (outcome, text) = outcome_texts(&provider).pop().expect("tool result");
    assert_eq!(
        outcome,
        if launch {
            EffectOutcome::Failed
        } else {
            EffectOutcome::Applied
        },
        "{diagnostics}"
    );
    serde_json::from_str(&text).unwrap()
}

fn diagnostic() -> String {
    let mut text = "a".repeat(4095);
    text.push_str("路径/账单.rs:7\n");
    text.push_str(&"b".repeat(4095 + 4096 - 2 - text.len()));
    text.push_str("🧪 FAILED 退款金额不符\n");
    text
}

fn run_once(root: &Path, text: impl AsRef<[u8]>) -> Value {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("error"), text).unwrap();
    let result = tool(
        &mut session(root),
        PROCESS_RUN_OPERATION,
        json!({
            "argv":["/bin/sh","-c","echo checked >> runs; cat error >&2; exit 7"],
            "filesystem_scope":"workspace", "network_scope":"denied"
        }),
    );
    assert_eq!(result["exit_code"], 7, "{result}");
    result["stderr_read"].clone()
}

#[test]
fn foreground_cli_follows_next_across_chinese_paths_and_emoji_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let text = diagnostic();
    run_once(root.path(), &text);
    let mut runtime = session(root.path());
    let mut provider = ScriptedProvider::default();
    let mut command = "/tools 1 stderr 0".to_owned();
    let mut copied = String::new();
    loop {
        let screen = cli(&mut runtime, &mut provider, Some(&command));
        assert!(
            !screen.contains('�'),
            "{}",
            &screen[screen.floor_char_boundary(screen.len().saturating_sub(160))..]
        );
        let start = copied.len();
        let end = text.floor_char_boundary(start + 4096);
        let header = format!("stderr · retained bytes {start}..{end} of {}\n", text.len());
        let (_, body) = screen.split_once(&header).expect("actual page range");
        let page = &body[..end - start];
        assert_eq!(page, &text[start..end]);
        copied.push_str(page);
        let next = screen.lines().find_map(|s| s.strip_prefix("Next: "));
        let Some(next) = next else { break };
        command = next.to_owned();
        assert_eq!(command, format!("/tools 1 stderr {end}"));
    }
    assert_eq!(copied, text);
    assert!(provider.requests.is_empty());
    assert_eq!(
        fs::read_to_string(root.path().join("workspace/runs")).unwrap(),
        "checked\n"
    );
}

#[test]
fn foreground_model_copies_the_exact_failure_via_next_offset_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let text = diagnostic();
    let mut request = run_once(root.path(), &text);
    request.as_object_mut().unwrap().remove("operation");
    let mut runtime = session(root.path());
    let mut copied = String::new();
    loop {
        let page = tool(&mut runtime, PROCESS_OUTPUT_READ_OPERATION, request.clone());
        assert_eq!(page["offset"], copied.len());
        let block = page["bytes"].as_str().unwrap();
        assert!(!block.contains('�'), "offset {}", copied.len());
        assert!(!block.is_empty() && block.len() <= 4096);
        copied.push_str(block);
        if page["next_offset"].is_null() {
            break;
        }
        assert_eq!(page["next_offset"], copied.len());
        request["offset"] = page["next_offset"].clone();
    }
    assert_eq!(copied, text);
    assert_eq!(
        fs::read_to_string(root.path().join("workspace/runs")).unwrap(),
        "checked\n"
    );
}

// Read the live tail twice before allowing the command to finish its emoji.
struct LiveRead {
    workspace: std::path::PathBuf,
    script: ScriptedProvider,
    task: String,
    pages: Vec<Value>,
}

impl codepursuit_core::ProviderPort for LiveRead {
    fn send(
        &mut self,
        request: codepursuit_core::ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, codepursuit_core::RuntimePortError> {
        let (name, arguments) = if self.script.requests.is_empty() {
            (
                PROCESS_RUN_OPERATION,
                json!({
                    "argv":["/bin/sh","-c","echo checked >> runs; cat part >&2; touch ready; while [ ! -f release ]; do sleep 0.02; done; cat rest >&2; exit 7"],
                    "background":true, "filesystem_scope":"workspace", "network_scope":"denied",
                    "timeout_ms":15000
                }),
            )
        } else {
            self.script.requests.push(request.clone());
            let (_, text) = outcome_texts(&self.script).pop().unwrap();
            self.script.requests.pop();
            let result: Value = serde_json::from_str(&text).unwrap();
            match result["operation"].as_str().unwrap() {
                PROCESS_RUN_OPERATION => {
                    self.task = result["task_id"].as_str().unwrap().into();
                    assert_eq!(result["ready"], true, "{result}");
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !self.workspace.join("ready").exists() {
                        assert!(std::time::Instant::now() < deadline);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    (
                        PROCESS_TASK_OUTPUT_OPERATION,
                        json!({"task_id":self.task,"stream":"stderr","offset":0}),
                    )
                }
                PROCESS_TASK_OUTPUT_OPERATION => {
                    let next = result["next_offset"].clone();
                    self.pages.push(result);
                    if self.pages.len() == 3 {
                        fs::write(self.workspace.join("release"), "").unwrap();
                        (
                            PROCESS_TASK_STATUS_OPERATION,
                            json!({"task_id":self.task,"wait_ms":5000}),
                        )
                    } else {
                        (
                            PROCESS_TASK_OUTPUT_OPERATION,
                            json!({"task_id":self.task,"stream":"stderr","offset":next}),
                        )
                    }
                }
                PROCESS_TASK_STATUS_OPERATION => {
                    assert_eq!(result["exit_code"], 7, "{result}");
                    return self.script.send(request);
                }
                _ => panic!("unexpected result {result}"),
            }
        };
        self.script.calls.push_back((name, arguments));
        self.script.send(request)
    }

    fn cancel(
        &mut self,
        id: &codepursuit_protocol::ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, codepursuit_core::RuntimePortError>
    {
        self.script.cancel(id)
    }
}

impl codepursuit::CancellableProviderPort for LiveRead {
    type Cancellation = codepursuit_platform::ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        Self::Cancellation::default()
    }
}

#[test]
fn background_partial_live_tail_can_be_polled_and_completed_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let text = diagnostic();
    let emoji = text.find('🧪').unwrap();
    let (prefix, rest) = text.as_bytes().split_at(emoji + 2);
    fs::write(workspace.join("part"), prefix).unwrap();
    fs::write(workspace.join("rest"), rest).unwrap();
    let mut live = LiveRead {
        workspace,
        script: ScriptedProvider::default(),
        task: String::new(),
        pages: vec![],
    };
    cli(&mut session(root.path()), &mut live, None);
    assert_eq!(live.pages.len(), 3);
    assert_eq!(live.pages[0]["next_offset"], 4095);
    assert_eq!(live.pages[1]["offset"], 4095);
    assert_eq!(live.pages[1]["next_offset"], emoji);
    assert_eq!(live.pages[2]["stored_bytes"], prefix.len());
    assert_eq!(live.pages[2]["bytes"], "");
    assert_eq!(live.pages[2]["next_offset"], emoji);
    let mut reopened = session(root.path());
    let last = tool(
        &mut reopened,
        PROCESS_TASK_OUTPUT_OPERATION,
        json!({"task_id":live.task,"stream":"stderr","offset":live.pages[2]["next_offset"]}),
    );
    assert!(last["next_offset"].is_null());
    let copied: String = live
        .pages
        .iter()
        .chain([&last])
        .map(|p| p["bytes"].as_str().unwrap())
        .collect();
    assert_eq!(copied, text);
    let mut provider = ScriptedProvider::default();
    let screen = cli(
        &mut reopened,
        &mut provider,
        Some(&format!("/tasks output {} stderr 4095", live.task)),
    );
    assert!(screen.contains(&text[4095..emoji]));
    assert!(screen.contains(&format!("Next: /tasks output {} stderr {emoji}", live.task)));
    assert!(!screen.contains('�'));
    assert!(provider.requests.is_empty());
    assert_eq!(
        fs::read_to_string(live.workspace.join("runs")).unwrap(),
        "checked\n"
    );
}

#[test]
fn retained_gap_keeps_original_binary_bytes_but_never_fabricates_an_emoji() {
    use codepursuit_protocol::{EffectId, ModelAttemptId, ToolOutputStream};
    use codepursuit_storage::{MAX_TOOL_OUTPUT_ARTIFACT_BYTES, SqliteRuntimeJournal};

    let root = tempfile::tempdir().unwrap();
    let seam = MAX_TOOL_OUTPUT_ARTIFACT_BYTES / 2;
    let (left, right) = "🧪".as_bytes().split_at(2);
    let mut data = vec![b'a'; seam - left.len()];
    data.extend_from_slice(left);
    data.extend_from_slice(b"omitted");
    data.extend_from_slice(right);
    data.extend_from_slice(b"\xff\x1b[31m");
    data.extend_from_slice("错误\n".as_bytes());
    data.resize(seam * 2 + 7, b'b');
    let mut request = run_once(root.path(), &data);
    let journal = SqliteRuntimeJournal::open_read_only(
        root.path().join("session.db"),
        SessionId::new("f5").unwrap(),
    )
    .unwrap();
    let store = journal
        .tool_output_store(root.path().join("session.db.cas"))
        .unwrap();
    let raw = store
        .read(
            &ModelAttemptId::new(request["attempt_id"].as_str().unwrap()).unwrap(),
            &EffectId::new(request["effect_id"].as_str().unwrap()).unwrap(),
            ToolOutputStream::Stderr,
            (seam - 2) as u64,
            4,
        )
        .unwrap();
    assert_eq!(raw.bytes, "🧪".as_bytes());
    assert_eq!(raw.next_offset, Some(seam as u64 + 2));
    drop(journal);

    let mut reopened = session(root.path());
    let screen = cli(
        &mut reopened,
        &mut ScriptedProvider::default(),
        Some(&format!(
            "/tools 1 stderr {}\n/tools 1 stderr {seam}",
            seam - 2
        )),
    );
    request.as_object_mut().unwrap().remove("operation");
    request["offset"] = json!(seam - 2);
    request["max_bytes"] = json!(16);
    let head = tool(
        &mut reopened,
        PROCESS_OUTPUT_READ_OPERATION,
        request.clone(),
    );
    assert_eq!(head["head_bytes"], seam);
    assert_eq!(head["unavailable_bytes"], 7);
    assert!(!head["bytes"].as_str().unwrap().contains('🧪'), "{head}");
    assert!(screen.contains(&format!("Original bytes {seam}..{} unavailable", seam + 7)));
    assert!(screen.contains(&format!("Next: /tools 1 stderr {seam}")));
    assert!(screen.contains("\\u{001B}[31m错误"));
    assert!(!screen.contains('🧪') && !screen.contains('\x1b'));

    assert_eq!(head["next_offset"], seam);
    assert_eq!(head["bytes"], String::from_utf8_lossy(left).as_ref());
    request["offset"] = head["next_offset"].clone();
    let tail = tool(&mut reopened, PROCESS_OUTPUT_READ_OPERATION, request);
    assert_eq!(
        tail["bytes"],
        String::from_utf8_lossy(&data[seam + 7..seam + 7 + 16]).as_ref()
    );
    assert_eq!(tail["next_offset"], seam + 16);
    assert_eq!(
        fs::read_to_string(root.path().join("workspace/runs")).unwrap(),
        "checked\n"
    );
}
