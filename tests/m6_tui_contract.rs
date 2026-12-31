use std::process::Command;

#[path = "support/scripted_tools.rs"]
mod scripted_tools;

fn codepursuit() -> Command {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
}

#[test]
fn tui_accepts_default_config_syntax_but_still_requires_a_real_terminal() {
    let missing = codepursuit().arg("tui").output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("tui requires terminal stdin and stdout")
    );

    let non_terminal = codepursuit()
        .args(["tui", "--config", "unused.json"])
        .output()
        .unwrap();
    assert_eq!(non_terminal.status.code(), Some(2));
    assert!(non_terminal.stdout.is_empty());
    let diagnostic = String::from_utf8(non_terminal.stderr).unwrap();
    assert!(diagnostic.contains("tui requires terminal stdin and stdout"));
    assert!(diagnostic.contains("use `codepursuit run` otherwise"));
}

#[cfg(unix)]
#[test]
fn tui_supports_real_keyboard_discovery_inspection_completion_and_resize() {
    let status = Command::new("python3")
        .arg(format!(
            "{}/tests/support/tui_pty_smoke.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn tui_suspends_and_resumes_through_interactive_shell_job_control() {
    let status = Command::new("python3")
        .arg(format!(
            "{}/tests/support/tui_suspend_pty.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn tui_resumes_by_task_text_and_searches_saved_results_without_a_new_request() {
    const TEST: &str = "tui_resumes_by_task_text_and_searches_saved_results_without_a_new_request";
    if std::env::var("DEEPSEEK_API_KEY").as_deref() != Ok("local-tui-search-fixture") {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([TEST, "--exact", "--nocapture"])
            .env("DEEPSEEK_API_KEY", "local-tui-search-fixture")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let temporary = Command::new("mktemp")
        .args(["-d", "/tmp/codepursuit-search-pty-XXXXXX"])
        .output()
        .unwrap();
    assert!(temporary.status.success());
    let root = std::path::PathBuf::from(String::from_utf8(temporary.stdout).unwrap().trim());
    struct FixtureDirectory(std::path::PathBuf);
    impl Drop for FixtureDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _fixture = FixtureDirectory(root.clone());
    let config_path = root.join("config.json");
    let initialized = codepursuit()
        .args(["init", "--config"])
        .arg(&config_path)
        .arg("--workspace")
        .arg(&root)
        .args(["--provider", "deepseek", "--model", "fixture-model"])
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    // Any accidental dispatch can only reach a closed local port, never a Provider.
    document["provider"]["origin"] = "https://127.0.0.1:1".into();
    document["instruction_policy"] = "disabled".into();
    std::fs::write(&config_path, serde_json::to_vec(&document).unwrap()).unwrap();
    let config = codepursuit::ProductConfig::from_json(&document.to_string()).unwrap();
    let mut product = codepursuit::Product::open_or_create(
        config,
        codepursuit_platform::ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let contents = format!(
        "{}retained-tool-marker 设计结果\n{}",
        "earlier line\n".repeat(40),
        "later line\n".repeat(40)
    );
    std::fs::write(root.join("notes.txt"), contents).unwrap();
    let mut provider = scripted_tools::ScriptedProvider {
        final_text: Some("local task complete [源码](notes.txt#L41)"),
        calls: std::collections::VecDeque::from([(
            "workspace.read",
            serde_json::json!({"schema_version":1,"path":"notes.txt"}),
        )]),
        ..Default::default()
    };
    scripted_tools::run(product.parts_mut().0, &mut provider);
    assert!(
        scripted_tools::outcome_texts(&provider)
            .iter()
            .any(|(_, text)| text.contains("retained-tool-marker"))
    );
    let before = product.parts_mut().0.cursor();
    drop(product);
    let config = codepursuit::ProductConfig::from_json(&document.to_string()).unwrap();
    let mut journal = codepursuit_storage::SqliteRuntimeJournal::open(
        config.database_path(),
        config.session_id().clone(),
    )
    .unwrap();
    journal
        .save_input_draft("initial persisted composer".to_owned(), Vec::new())
        .unwrap();
    drop(journal);
    let config = codepursuit::ProductConfig::from_json(&document.to_string()).unwrap();
    let mut journal = codepursuit_storage::SqliteRuntimeJournal::open(
        config.database_path(),
        config.session_id().clone(),
    )
    .unwrap();
    let checkpoint = codepursuit_protocol::CheckpointId::new("picker-checkpoint").unwrap();
    let revision = journal.projection().revision();
    journal
        .create_checkpoint(checkpoint.clone(), revision)
        .unwrap();
    drop(journal);
    let child = codepursuit_storage::SqliteRuntimeJournal::fork_from_checkpoint(
        config.database_path(),
        checkpoint,
        codepursuit_protocol::SessionId::new("picker-fork").unwrap(),
    )
    .unwrap();
    drop(child);
    let status = Command::new("python3")
        .arg(format!(
            "{}/tests/support/tui_search_pty.py",
            env!("CARGO_MANIFEST_DIR")
        ))
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .arg(&config_path)
        .status()
        .unwrap();
    assert!(status.success());
    let config = codepursuit::ProductConfig::from_json(&document.to_string()).unwrap();
    let runtime = config
        .open_existing_session(config.session_id().clone())
        .unwrap();
    assert_eq!(
        runtime.cursor(),
        before,
        "search and draft navigation must not append a Turn or other durable event"
    );
    drop(runtime);
    let sessions =
        codepursuit_storage::SqliteRuntimeJournal::list_sessions(config.database_path()).unwrap();
    assert_eq!(
        sessions.len(),
        3,
        "the in-TUI new task is independent of the original and its fork"
    );
    let new_id = sessions
        .iter()
        .find(|session| session.session_id() != config.session_id() && session.lineage().is_none())
        .unwrap()
        .session_id()
        .clone();
    let runtime = config.open_existing_session(new_id.clone()).unwrap();
    assert!(runtime.product_view().items.is_empty());
    drop(runtime);
    let mut new_product = codepursuit::Product::open_existing(
        config,
        new_id,
        codepursuit_platform::ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut new_provider = scripted_tools::ScriptedProvider {
        calls: std::collections::VecDeque::from([(
            "workspace.read",
            serde_json::json!({"schema_version":1,"path":"notes.txt"}),
        )]),
        ..Default::default()
    };
    scripted_tools::run(new_product.parts_mut().0, &mut new_provider);
    assert_eq!(new_provider.requests.len(), 2);
    let first_context = match &new_provider.requests[0] {
        codepursuit_core::ProviderRequest::Start { context, .. }
        | codepursuit_core::ProviderRequest::Continue { context, .. } => context,
        codepursuit_core::ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    assert!(!first_context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        codepursuit_core::ContextFragmentContent::ToolOutcome { .. }
    )));
    assert!(
        scripted_tools::outcome_texts(&new_provider)
            .iter()
            .any(|(_, text)| text.contains("retained-tool-marker"))
    );
    drop(new_product);
    std::fs::remove_dir_all(root).unwrap();
}
