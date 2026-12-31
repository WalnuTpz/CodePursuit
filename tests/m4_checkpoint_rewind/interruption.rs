use super::recovery::start_child;
use super::*;

fn child_id(fixture: &RewindFixture) -> SessionId {
    dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap()
    .child_session_id()
    .clone()
}

fn preview(fixture: &RewindFixture, root: &Path, code: i32) -> serde_json::Value {
    let output = fixture.cli(root, &["--json"]);
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn interrupted_create(
    directory: &TestDirectory,
    at: WorkspaceWriteStage,
) -> (RewindFixture, PathBuf, SessionId) {
    let (mut fixture, target) = rewind_history_fixture(directory);
    execute_delete(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "file.txt",
        b"A",
        |kind| format!("history-delete-{kind}"),
    );
    assert!(!target.try_exists().unwrap());

    let child_id = child_id(&fixture);
    let (mut child, turn, attempt) =
        start_child(&fixture.database, &fixture.checkpoint_id, &child_id);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute_mutation(
            &mut child,
            &fixture.cas,
            &fixture.workspace,
            &child_id,
            &turn,
            &attempt,
            "file.txt",
            ManagedMutationOperation::Create,
            b"",
            Some(b"A"),
            Some(0o644),
            Some(ManagedWriteStage::Filesystem(at)),
            |kind| format!("{}:rewind:{kind}:0", child_id.as_str()),
        );
    }))
    .expect_err("the inverse create should stop at the specified stage");
    let record = &child.projection().managed_mutations()[0];
    assert_eq!(
        child.managed_mutation_status(record.mutation_id()),
        Some(ManagedMutationStatus::Prepared)
    );
    (fixture, target, child_id)
}

#[test]
fn rewind_resumes_a_create_from_its_original_staging_file() {
    let directory = TestDirectory::new();
    let (fixture, target, _) =
        interrupted_create(&directory, WorkspaceWriteStage::StagingDirectorySynced);
    let root = target.parent().unwrap();
    let plan = preview(&fixture, root, 0);
    assert!(!target.try_exists().unwrap());
    let token = plan["preview_id"].as_str().unwrap();
    let applied = fixture.cli(root, &["--json", "--apply", "--confirm-scope", token]);
    assert!(applied.status.success(), "{applied:?}");
    assert_eq!(fs::read(&target).unwrap(), b"A");
}

#[test]
fn rewind_rejects_replacement_of_the_reviewed_stage_before_open() {
    let directory = TestDirectory::new();
    let (fixture, target, child_id) =
        interrupted_create(&directory, WorkspaceWriteStage::StagingDirectorySynced);
    let child = SqliteRuntimeJournal::open_read_only(&fixture.database, child_id).unwrap();
    let record = &child.projection().managed_mutations()[0];
    let workspace = &fixture.workspace;
    let name = workspace.auxiliary_entry_name(record);
    let stage = target.with_file_name(&name);
    let stage_path = WorkspaceRelativePathV1::new(name).unwrap();
    let ExpectedWorkspaceBaseV1::Existing { identity, .. } =
        workspace.inspect_expected_base(&stage_path).unwrap()
    else {
        panic!("missing stage")
    };
    let replacement = target.with_file_name("replacement");
    fs::copy(&stage, &replacement).unwrap();
    let inode = fs::metadata(&replacement).unwrap().ino();
    let mut replace = |event| {
        if event == WorkspaceWriteStage::ExpectedBaseValidated {
            fs::rename(&replacement, &stage).unwrap();
        }
    };
    let result = workspace.resume_staged_create(record, Some(b"A"), &identity, &mut replace);
    assert!(
        matches!(
            result,
            Err(codepursuit_platform::WorkspaceFsError::RecoveryRequired)
        ),
        "{result:?}, reviewed {identity:?}"
    );
    assert!(!target.try_exists().unwrap());
    assert_eq!(fs::metadata(stage).unwrap().ino(), inode);
}

#[test]
fn rewind_reopen_finishes_recording_an_unknown_create_without_republishing() {
    let directory = TestDirectory::new();
    let (fixture, target, child_id) =
        interrupted_create(&directory, WorkspaceWriteStage::TargetAtomicallyPublished);
    let root = target.parent().unwrap();
    fs::remove_file(&target).unwrap();
    let mut child = SqliteRuntimeJournal::open(&fixture.database, child_id.clone()).unwrap();
    let mutation = child.projection().managed_mutations()[0]
        .mutation_id()
        .clone();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ManagedWriteRuntime::execute_or_recover(
            &mut child,
            &fixture.cas,
            &fixture.workspace,
            &mutation,
            &commands(&|kind| format!("{}:rewind:{kind}:0", child_id.as_str())),
            Some(&mut |stage| {
                if stage == ManagedWriteStage::MutationRecoveryRequiredDurable {
                    panic!("interrupt after recording the failure");
                }
            }),
        )
        .unwrap();
    }))
    .expect_err("the first settlement was interrupted");
    assert_eq!(
        child.managed_mutation_status(&mutation),
        Some(ManagedMutationStatus::RecoveryRequired)
    );
    assert!(
        child
            .projection()
            .current_turn()
            .unwrap()
            .terminal()
            .is_none()
    );
    drop(child);
    let plan = preview(&fixture, root, 0);
    let token = plan["preview_id"].as_str().unwrap();
    let applied = fixture.cli(root, &["--json", "--apply", "--confirm-scope", token]);
    assert_eq!(applied.status.code(), Some(4), "{applied:?}");
    let reopened = SqliteRuntimeJournal::open_read_only(&fixture.database, child_id).unwrap();
    assert_eq!(
        reopened.projection().current_turn().unwrap().terminal(),
        Some(codepursuit_core::TurnTerminalState::RecoveryRequired)
    );
    assert!(
        reopened
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()[0]
            .committed_outcome()
            .is_some()
    );
    assert!(!target.try_exists().unwrap());
}

#[test]
fn rewind_preserves_manual_deletion_after_preview_of_interrupted_create() {
    let directory = TestDirectory::new();
    let (fixture, target, child_id) =
        interrupted_create(&directory, WorkspaceWriteStage::TargetAtomicallyPublished);
    let root = target.parent().unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"A");

    let plan = preview(&fixture, root, 0);
    assert_eq!(plan["existing_child_session_id"], child_id.as_str());
    assert_eq!(plan["changes"][0]["operation"], "create");
    let token = plan["preview_id"].as_str().unwrap();
    fs::remove_file(&target).unwrap();
    let applied = fixture.cli(root, &["--json", "--apply", "--confirm-scope", token]);
    assert_eq!(applied.status.code(), Some(4), "{applied:?}");
    assert!(!target.try_exists().unwrap());
    let blocked = preview(&fixture, root, 4);
    assert_eq!(blocked["blockers"][0]["path"], "file.txt");
    assert!(!target.try_exists().unwrap());

    // Exercise the last write check separately. A user can remove the file
    // between reviewing the plan and reconciling a previously started write.
    let mut child = SqliteRuntimeJournal::open(&fixture.database, child_id.clone()).unwrap();
    let mutation = child.projection().managed_mutations()[0]
        .mutation_id()
        .clone();
    let result = ManagedWriteRuntime::execute_or_recover(
        &mut child,
        &fixture.cas,
        &fixture.workspace,
        &mutation,
        &commands(&|kind| format!("{}:rewind:{kind}:0", child_id.as_str())),
        None,
    )
    .unwrap();
    assert!(
        matches!(result, ManagedWriteOutcome::RecoveryRequired { .. }),
        "{result:?}"
    );
    assert!(!target.try_exists().unwrap());
}

#[test]
fn rewind_preview_requires_recovery_after_reopening_a_stopped_attempt() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    let root = target.parent().unwrap();
    fixture.replace("file.txt", b"A", b"B", "first");
    let child_id = child_id(&fixture);
    drop(start_child(
        &fixture.database,
        &fixture.checkpoint_id,
        &child_id,
    ));

    let reopened = codepursuit::SessionRuntime::open(
        &fixture.database,
        root,
        child_id.clone(),
        fixture.workspace.binding().workspace_id().clone(),
        fixture.parent.session_descriptor().unwrap(),
        codepursuit::BuiltinToolPolicy::Coding,
        codepursuit::SessionApproval::Deny,
        codepursuit::WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(
        reopened.projection().current_turn().unwrap().terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    drop(reopened);

    let plan = preview(&fixture, root, 4);
    assert_eq!(plan["existing_child_session_id"], child_id.as_str());
    assert_eq!(plan["outcome"]["state"], "recovery_required");
    assert_eq!(fs::read(&target).unwrap(), b"B");
}
