#![cfg(unix)]

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;

use codepursuit::{
    CancellableProviderPort, LocalConfigDisplay, Product, ProductConfig, TuiDraftCache, TuiOutcome,
    serve_tui,
};
use codepursuit_core::{
    ContextFragmentContent, ProviderCancellationOutcome, ProviderEvent, ProviderPort,
    ProviderRequest, RuntimePortError,
};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{CanonicalToolOutcome, ModelAttemptId};

#[path = "support/scripted_tools.rs"]
#[allow(dead_code)] // This integration test consumes only the scripted Provider contract subset.
mod scripted_tools;

const TEST_NAME: &str = "keyboard_notifications_use_real_tui_and_do_not_replay_history";
const WORKER_SENTINEL: &str = "CODEPURSUIT_N19_NOTIFICATION_WORKER";
const RUN_ROOT: &str = "CODEPURSUIT_N19_NOTIFICATION_RUN_ROOT";
const ENABLED: &str = "CODEPURSUIT_N19_NOTIFICATION_ENABLED";

/// Drives public `serve_tui` in an OS PTY with a deterministic in-process
/// Provider. The Python parent sends only keyboard/focus/resize input; it
/// never sends mouse or clipboard events.
#[test]
fn keyboard_notifications_use_real_tui_and_do_not_replay_history() {
    if env::var_os(WORKER_SENTINEL).is_some() {
        run_worker();
        return;
    }

    let status = Command::new("python3")
        .arg(format!(
            "{}/tests/support/tui_notifications_pty.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        // The exact test worker sentinel lives in this integration-test
        // executable; the product binary is deliberately not used as worker.
        .arg(env::current_exe().expect("test worker executable path"))
        .arg(TEST_NAME)
        .arg(env!("CARGO_MANIFEST_DIR"))
        // Public inspect is the stable Owner-state waiter for successive
        // same-label user.ask cards; the PTY worker remains this test binary.
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .expect("Python PTY driver must be available");
    assert!(status.success(), "N19 notification keyboard PTY failed");
}

struct DelayedScriptedProvider {
    scripted: scripted_tools::ScriptedProvider,
    delay_final_completion: bool,
}

impl ProviderPort for DelayedScriptedProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        // The first dispatch proposes the write, the next two ask questions,
        // and the fourth dispatch is the final answer after approvals/answers.
        if self.delay_final_completion && self.scripted.requests.len() == 3 {
            thread::sleep(Duration::from_millis(5_500));
        }
        self.scripted.send(request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.scripted.cancel(attempt_id)
    }
}

impl CancellableProviderPort for DelayedScriptedProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.scripted.set_tool_directory(tools)
    }
}

fn run_worker() {
    let root = PathBuf::from(env::var_os(RUN_ROOT).expect("PTY parent supplies run root"));
    let enabled = env::var(ENABLED).as_deref() == Ok("1");
    assert!(root.is_dir(), "PTY parent creates an isolated workspace");
    assert!(env::var_os("CODEPURSUIT_N19_NOTIFICATION_CREDENTIAL").is_some());

    let workspace = root.join("workspace");
    let database = root.join("data/session.db");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let config_path = root.join("config.json");
    let config_json = serde_json::json!({
        "schema_version": 2,
        "tui_notifications": enabled,
        "database_path": database,
        "workspace_root": workspace,
        "session_id": "n19-notifications-pty-session",
        "workspace_id": "n19-notifications-pty-workspace",
        "provider": {
            "kind": "openai",
            "origin": "https://127.0.0.1:1",
            "base_path": "/v1",
            "destination_fingerprint": "n19-notification-fixed-provider-v1",
            "api_revision": "responses-v1",
            "model": "fixture-model",
            "transport_options_fingerprint": "n19-notification-transport-v1",
            "credential_env": "CODEPURSUIT_N19_NOTIFICATION_CREDENTIAL"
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
    let disclosure = config.invocation_disclosure();
    let config_display = LocalConfigDisplay::from_config(
        config_path.clone(),
        "N19 fixed-provider PTY fixture",
        config.workspace_root().to_path_buf(),
        &config,
    );
    let mut product =
        Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    assert_eq!(product.tui_notifications(), enabled);
    assert!(product.interactive_approval());

    let mut provider = DelayedScriptedProvider {
        scripted: scripted_tools::ScriptedProvider {
            calls: VecDeque::from([
                (
                    "workspace.write",
                    serde_json::json!({
                        "schema_version": 1,
                        "path": "invoice.py",
                        "content": "amount = 42  # half-up display; tax excluded\n"
                    }),
                ),
                (
                    "user.ask",
                    serde_json::json!({
                        "schema_version": 1,
                        "question": "Which rounding rule should the invoice display use?",
                        "choices": ["Half up", "Banker's rounding"]
                    }),
                ),
                (
                    "user.ask",
                    serde_json::json!({
                        "schema_version": 1,
                        "question": "Should the displayed total include tax?",
                        "choices": ["Include tax", "Exclude tax"]
                    }),
                ),
            ]),
            final_text: Some("N19_FIXED_PROVIDER_TASK_COMPLETE"),
            ..Default::default()
        },
        delay_final_completion: enabled,
    };

    let mut drafts = TuiDraftCache::default();
    let interactive_approval = product.interactive_approval();
    let (runtime, _, _) = product.parts_mut();
    let first = serve_tui(
        runtime,
        &mut provider,
        interactive_approval,
        enabled,
        &disclosure,
        &config_display,
        &mut drafts,
        |_, _| Ok(None),
        None,
    )
    .unwrap();
    assert!(matches!(
        first,
        TuiOutcome::Exit(codepursuit::RunExit::Success)
    ));
    assert_eq!(
        fs::read(workspace.join("invoice.py")).unwrap(),
        b"amount = 42  # half-up display; tax excluded\n"
    );
    assert_eq!(provider.scripted.requests.len(), 5);
    // The input answer is attached to the next Provider request: request 2
    // carries the first answer, request 3 the second.
    assert!(request_has_tool_result(
        &provider.scripted.requests[2],
        "Half up"
    ));
    assert!(request_has_tool_result(
        &provider.scripted.requests[3],
        "Exclude tax"
    ));
    let committed = runtime
        .projection()
        .current_turn()
        .and_then(|turn| turn.terminal());
    assert_eq!(
        committed,
        Some(codepursuit_core::TurnTerminalState::Committed)
    );

    // Re-open the same Product config and Session with the same public TUI
    // entry point. Startup must not replay the prior completed Turn or ask.
    drop(product);
    let config = ProductConfig::from_json(&config_json.to_string()).unwrap();
    let disclosure = config.invocation_disclosure();
    let config_display = LocalConfigDisplay::from_config(
        config_path,
        "N19 fixed-provider PTY fixture reopen",
        workspace,
        &config,
    );
    let mut reopened =
        Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    assert_eq!(reopened.tui_notifications(), enabled);
    let interactive_approval = reopened.interactive_approval();
    let (runtime, _, _) = reopened.parts_mut();
    let second = serve_tui(
        runtime,
        &mut provider,
        interactive_approval,
        enabled,
        &disclosure,
        &config_display,
        &mut drafts,
        |_, _| Ok(None),
        None,
    )
    .unwrap();
    assert!(matches!(
        second,
        TuiOutcome::Exit(codepursuit::RunExit::Success)
    ));
    assert_eq!(
        provider.scripted.requests.len(),
        5,
        "reopen must make no Provider request"
    );
    assert_eq!(provider.scripted.calls.len(), 0);
}

fn request_has_tool_result(request: &ProviderRequest, expected: &str) -> bool {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context.fragments().iter().any(|fragment| {
        let ContextFragmentContent::ToolOutcome {
            outcome: CanonicalToolOutcome::Effect(effect),
            ..
        } = fragment.content()
        else {
            return false;
        };
        effect
            .result
            .as_ref()
            .is_some_and(|result| result.content().as_str().contains(expected))
    })
}
