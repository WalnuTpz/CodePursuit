use super::*;
use codepursuit_core::ToolEffectPhase;
use codepursuit_protocol::EffectOutcome;
use std::io::Write;

#[test]
fn rewind_cli_resumes_after_the_first_inverse_without_rewriting_staged_edits() {
    assert_two_file_recovery(None);
}

#[test]
fn rewind_cli_settles_a_finalized_inverse_missing_its_effect_outcome() {
    assert_two_file_recovery(Some(ManagedWriteStage::MutationFinalizedDurable));
}

pub(super) fn start_child(
    database: &Path,
    checkpoint_id: &CheckpointId,
    child_id: &SessionId,
) -> (SqliteRuntimeJournal, TurnId, ModelAttemptId) {
    let mut child = SqliteRuntimeJournal::fork_from_checkpoint(
        database,
        checkpoint_id.clone(),
        child_id.clone(),
    )
    .unwrap();
    let prefix = format!("{}:rewind", child_id.as_str());
    let turn_id = TurnId::new(format!("{prefix}:turn")).unwrap();
    let attempt_id = ModelAttemptId::new(format!("{prefix}:attempt")).unwrap();
    commit_action(
        &mut child,
        &format!("{prefix}:start-turn"),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: format!("rewind to checkpoint {}", checkpoint_id.as_str()),
        }],
    );
    commit_action(
        &mut child,
        &format!("{prefix}:start-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    (child, turn_id, attempt_id)
}

fn interrupt_first_inverse(
    fixture: &RewindFixture,
    crash_at: Option<ManagedWriteStage>,
) -> SessionId {
    let child_id = dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap()
    .child_session_id()
    .clone();
    let (mut child, turn_id, attempt_id) =
        start_child(&fixture.database, &fixture.checkpoint_id, &child_id);
    let prefix = format!("{}:rewind", child_id.as_str());
    let mut run = || {
        execute_mutation(
            &mut child,
            &fixture.cas,
            &fixture.workspace,
            &child_id,
            &turn_id,
            &attempt_id,
            "file.txt",
            ManagedMutationOperation::Replace,
            b"B",
            Some(b"A"),
            Some(0o644),
            crash_at,
            |kind| format!("{prefix}:{kind}:0"),
        );
    };
    if crash_at.is_some() {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            .expect_err("the first inverse should be interrupted");
    } else {
        run();
    }
    drop(child);

    let reopened =
        SqliteRuntimeJournal::open_read_only(&fixture.database, child_id.clone()).unwrap();
    let mutation_id = WorkspaceMutationId::new(format!("{prefix}:mutation:0")).unwrap();
    assert_eq!(
        reopened.managed_mutation_status(&mutation_id),
        Some(ManagedMutationStatus::Finalized)
    );
    let call = &reopened
        .projection()
        .current_attempt()
        .unwrap()
        .tool_calls()[0];
    assert_eq!(call.committed_outcome().is_some(), crash_at.is_none());
    let expected_phase = if crash_at.is_some() {
        ToolEffectPhase::Started
    } else {
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
    };
    assert_eq!(call.effect().unwrap().phase(), expected_phase);
    child_id
}

fn assert_two_file_recovery(crash_at: Option<ManagedWriteStage>) {
    let directory = TestDirectory::new();
    let (mut fixture, first) = rewind_history_fixture(&directory);
    let root = first.parent().unwrap();
    let second = root.join("second.txt");
    fs::write(&second, b"C").unwrap();
    fixture.replace("file.txt", b"A", b"B", "first");
    fixture.replace("second.txt", b"C", b"D", "second");
    let workspace_id = fixture.workspace.binding().workspace_id();
    let sessions = || SqliteRuntimeJournal::list_sessions(&fixture.database).unwrap();
    let preview = |code| {
        let output = fixture.cli(root, &["--json"]);
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let apply = |plan: &serde_json::Value| {
        let token = plan["preview_id"].as_str().expect("missing preview_id");
        fixture.cli(root, &["--json", "--apply", "--confirm-scope", token])
    };
    let original = preview(0);
    let child_id = interrupt_first_inverse(&fixture, crash_at);
    let interrupted = sessions();
    assert_eq!(fs::read(&first).unwrap(), b"A");
    assert_eq!(fs::read(&second).unwrap(), b"D");

    fs::OpenOptions::new()
        .append(true)
        .open(&first)
        .unwrap()
        .write_all(b" + manual")
        .unwrap();
    for args in [&["init", "-q"][..], &["add", "-f", "--", "file.txt"]] {
        let git = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(git.status.success(), "{git:?}");
    }
    let index = fs::read(root.join(".git/index")).unwrap();
    let assert_preserved = || {
        assert_eq!(fs::read(&first).unwrap(), b"A + manual");
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    };
    fs::write(&second, b"external").unwrap();
    assert_eq!(
        preview(4)["blockers"],
        json!([{"kind": "workspace_drift", "workspace_id": workspace_id, "path": "second.txt"}])
    );
    let blocked = apply(&original);
    assert_eq!(blocked.status.code(), Some(4), "{blocked:?}");
    assert_preserved();
    assert_eq!(fs::read(&second).unwrap(), b"external");
    assert_eq!(sessions(), interrupted);

    fs::write(&second, b"D").unwrap();
    let plan = preview(0);
    assert_eq!(plan["existing_child_session_id"], child_id.as_str());
    assert_eq!(
        plan["completed_paths"],
        json!([{"workspace_id": workspace_id, "path": "file.txt"}])
    );
    assert_eq!(sessions(), interrupted);
    assert_eq!(fs::read(&second).unwrap(), b"D");
    assert_eq!(plan["changes"].as_array().unwrap().len(), 1);
    assert_eq!(plan["changes"][0]["path"], "second.txt");
    assert_eq!(plan["changes"][0]["requires_reconciliation"], false);
    let human = fixture.cli(root, &[]);
    assert!(human.status.success(), "{human:?}");
    let human_plan = String::from_utf8(human.stdout).unwrap();
    print!("{human_plan}");
    assert!(human_plan.contains(&format!(
        "Already restored: {}:file.txt",
        workspace_id.as_str()
    )));
    assert!(human_plan.contains("replace second.txt"));
    let stale = apply(&original);
    assert_eq!(stale.status.code(), Some(4));
    assert_eq!(fs::read(&second).unwrap(), b"D");
    let applied = apply(&plan);
    assert!(applied.status.success(), "{applied:?}");
    let result: serde_json::Value = serde_json::from_slice(&applied.stdout).unwrap();
    let outcome = &result["outcome"];
    assert_eq!(outcome["child_session_id"], child_id.as_str());
    assert_eq!(outcome["state"], "completed");
    assert_eq!(
        outcome["completed_paths"],
        json!([
            {"workspace_id": workspace_id, "path": "file.txt"},
            {"workspace_id": workspace_id, "path": "second.txt"}
        ])
    );
    assert_preserved();
    assert_eq!(fs::read(&second).unwrap(), b"C");
    let child = SqliteRuntimeJournal::open_read_only(&fixture.database, child_id.clone()).unwrap();
    let calls = child.projection().current_attempt().unwrap().tool_calls();
    assert_eq!(calls.len(), 2);
    for call in calls {
        assert_eq!(
            call.effect().unwrap().phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );
        assert!(call.committed_outcome().is_some());
    }
    drop(child);

    let completed = sessions();
    assert_eq!(completed.len(), 2);
    fs::write(&second, b"edited after recovery").unwrap();
    let repeated = preview(0);
    assert_eq!(repeated["existing_child_session_id"], child_id.as_str());
    assert_eq!(repeated["completed_paths"], outcome["completed_paths"]);
    assert_eq!(repeated["changes"], json!([]));
    let retry = apply(&repeated);
    assert!(retry.status.success(), "{retry:?}");
    let queried: serde_json::Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(queried["outcome"]["child_session_id"], child_id.as_str());
    assert_eq!(queried["outcome"]["state"], "completed");
    assert_eq!(sessions(), completed);
    assert_preserved();
    assert_eq!(fs::read(&second).unwrap(), b"edited after recovery");
}
