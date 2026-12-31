use super::live_signal_tests::StartupNoRequests;
use super::*;
use codepursuit_protocol::{LocalShellScope, LocalShellStartedPayload};
use codepursuit_storage::SessionDescriptor;
use serde_json::Value;

fn reopen_after(seed: impl FnOnce(&mut SessionRuntime)) -> (tempfile::TempDir, SessionRuntime) {
    let root = tempfile::tempdir().unwrap();
    let config =
        crate::ProductConfig::from_json(include_str!("../../examples/config.v2.json")).unwrap();
    let descriptor =
        SessionDescriptor::new(config.provider_target().clone(), r#"{"schema_version":1}"#)
            .unwrap();
    let mut runtime = SessionRuntime::create(
        root.path().join("runtime.db"),
        root.path(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        crate::BuiltinToolPolicy::Coding,
        crate::SessionApproval::Full,
        crate::WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    seed(&mut runtime);
    let reopened = runtime
        .prepare_session(config.session_id().clone())
        .unwrap();
    (root, reopened)
}

fn invoke_without_dispatch(
    runtime: &mut SessionRuntime,
    invocation: CliInvocation,
) -> (RunExit, Value) {
    let mut provider = StartupNoRequests::default();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let options = CliOptions {
        prompt: Some("new request".into()),
        attachments: Vec::new(),
        interactive: false,
        input_echoes_to_diagnostics: false,
        json: true,
        interactive_approval: false,
        local_config_display: None,
    };
    let result = with_cli_input(io::empty(), options, |pump, options| {
        // A one-shot CLI receives no EOF after the prompt. Wake a stuck owner
        // with an error so waiting for another input always fails the test.
        let sender = pump.sender.clone();
        let (done, wait) = mpsc::channel::<()>();
        let watchdog = thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(Duration::from_secs(5))
            {
                let _ = sender.try_send(OwnerEvent::InputError(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "one-shot JSON invocation waited for more input after rejection",
                )));
            }
        });
        let result = serve_cli_on_pump(
            runtime,
            &mut provider,
            &mut output,
            &mut diagnostics,
            CliStart {
                options,
                configuration_adoption: false,
                invocation,
            },
            pump,
        );
        drop(done);
        watchdog.join().unwrap();
        result.map(|(exit, _)| exit)
    });
    assert_eq!(provider.preparations.load(Ordering::Relaxed), 0);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    let exit = result.unwrap();
    // Parsing the whole stream also rejects a second JSON result.
    let result: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        result["session_id"],
        runtime.projection().session_id().as_str()
    );
    (exit, result)
}

fn assert_rejected(runtime: &mut SessionRuntime, code: &str) -> RunExit {
    let (exit, rejection) = invoke_without_dispatch(
        runtime,
        CliInvocation::Run {
            stdin_material: None,
        },
    );
    assert_eq!(rejection["kind"], "run.rejected");
    assert_eq!(rejection["problem"]["code"], code);
    assert_eq!(rejection.get("turn_id"), Some(&Value::Null));
    assert_eq!(rejection["turn_created"], false);
    assert_eq!(rejection["provider_dispatched"], false);
    assert!(rejection.get("runtime").is_none());
    assert!(rejection.get("items").is_none());
    exit
}

#[test]
fn reopened_unsettled_shell_rejects_the_prompt_without_returning_the_old_turn() {
    let (_root, mut runtime) = reopen_after(|runtime| {
        runtime
            .start_local_shell(
                CommandId::new("old-shell-start").unwrap(),
                LocalShellStartedPayload {
                    turn_id: TurnId::new("old-shell-turn").unwrap(),
                    command: "echo old-shell".into(),
                    scope: LocalShellScope::Host,
                },
            )
            .unwrap();
    });
    assert!(runtime.current_local_shell().unwrap().outcome().is_none());
    assert_eq!(
        assert_rejected(&mut runtime, "session.action_required"),
        RunExit::ActionRequired
    );
}

fn reopen_unknown_background_process() -> (tempfile::TempDir, SessionRuntime) {
    let (root, runtime) = reopen_after(|runtime| {
        crate::task_wait::test_running_process_task(runtime);
    });
    assert!(runtime.has_unknown_background_processes().unwrap());
    assert!(runtime.projection().current_turn().is_none());
    (root, runtime)
}

#[test]
fn reopened_unknown_background_process_rejects_once_and_exits_without_more_input() {
    let (_root, mut runtime) = reopen_unknown_background_process();
    assert!(matches!(
        assert_rejected(&mut runtime, "background_process.outcome_unknown"),
        RunExit::Failed | RunExit::ActionRequired
    ));
}

#[test]
fn session_with_unknown_background_process_exits_with_product_view_without_more_input() {
    let (_root, mut runtime) = reopen_unknown_background_process();
    let (exit, view) = invoke_without_dispatch(&mut runtime, CliInvocation::Session);
    assert!(matches!(exit, RunExit::Failed | RunExit::ActionRequired));
    assert_eq!(view, serde_json::to_value(runtime.product_view()).unwrap());
    let tasks = view["background_tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["state"], "outcome_unknown");
}
