use super::*;

fn preview_id(fixture: &RewindFixture, root: &Path) -> String {
    let output = fixture.cli(root, &["--json"]);
    assert!(output.status.success(), "{output:?}");
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    plan["preview_id"].as_str().unwrap().to_owned()
}

#[test]
fn unrelated_move_does_not_allow_deleting_a_replaced_file_with_an_old_preview() {
    let directory = TestDirectory::new();
    let (mut fixture, source) = rewind_history_fixture(&directory);
    let root = source.parent().unwrap();
    fixture.move_file("file.txt", "moved", b"A");
    execute_mutation(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "created",
        ManagedMutationOperation::Create,
        b"",
        Some(b"new"),
        None,
        None,
        |kind| format!("history-create-{kind}"),
    );
    let token = preview_id(&fixture, root);
    let created = root.join("created");
    let original = fs::metadata(&created).unwrap();
    let copy = root.join("copy");
    fs::copy(&created, &copy).unwrap();
    fs::rename(copy, &created).unwrap();
    let replacement = fs::metadata(&created).unwrap();
    assert_eq!(original.mode(), replacement.mode());
    assert_ne!(original.ino(), replacement.ino());

    let apply = fixture.cli(root, &["--json", "--apply", "--confirm-scope", &token]);
    assert_eq!(apply.status.code(), Some(4), "{apply:?}");
    assert_eq!(fs::read(&created).unwrap(), b"new");
    assert_eq!(fs::metadata(&created).unwrap().ino(), replacement.ino());
    assert!(!source.exists());
    assert_eq!(fs::read(root.join("moved")).unwrap(), b"A");
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&fixture.database)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn failed_inverse_move_keeps_the_intermediate_path_unresolved_after_reopen() {
    let directory = TestDirectory::new();
    let root = directory.0.join("workspace");
    let old = root.join("old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("a"), b"A").unwrap();
    let mut fixture = started_rewind_fixture(&directory, &root, "chain");
    for (source, destination) in [("old/a", "b"), ("b", "c")] {
        execute_move(
            &mut fixture.parent,
            &fixture.cas,
            &fixture.workspace,
            &fixture.parent_id,
            &fixture.turn_id,
            &fixture.attempt_id,
            source,
            destination,
            b"A",
            None,
            |kind| format!("chain-{destination}-{kind}"),
        );
    }
    fs::set_permissions(&old, fs::Permissions::from_mode(0o500)).unwrap();
    let token = preview_id(&fixture, &root);
    let apply = fixture.cli(&root, &["--json", "--apply", "--confirm-scope", &token]);
    fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(apply.status.code(), Some(4), "{apply:?}");
    assert!(!old.join("a").exists());
    assert_eq!(fs::read(root.join("b")).unwrap(), b"A");
    assert!(!root.join("c").exists());

    let result: serde_json::Value = serde_json::from_slice(&apply.stdout).unwrap();
    let outcome = &result["outcome"];
    assert!(matches!(
        outcome["state"].as_str(),
        Some("conflict" | "recovery_required")
    ));
    let workspace_id = fixture.workspace.binding().workspace_id();
    let path = |name: &str| json!({"workspace_id": workspace_id, "path": name});
    assert_eq!(outcome["completed_paths"], json!([path("c")]));
    assert_eq!(outcome["managed_paths"], 1);
    assert_eq!(
        outcome["unresolved_paths"],
        json!([path("b"), path("old/a")])
    );

    let preview = fixture.cli(&root, &["--json"]);
    assert_eq!(preview.status.code(), Some(4), "{preview:?}");
    let plan: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(
        plan["existing_child_session_id"],
        outcome["child_session_id"]
    );
    assert_eq!(plan["outcome"], *outcome);
}

#[test]
fn finalized_inverse_move_keeps_the_pending_delete_bound_to_the_previewed_file() {
    let directory = TestDirectory::new();
    let root = directory.0.join("workspace");
    fs::create_dir(&root).unwrap();
    let mut fixture = started_rewind_fixture(&directory, &root, "create-move");
    execute_mutation(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "a",
        ManagedMutationOperation::Create,
        b"",
        Some(b"new"),
        None,
        None,
        |kind| format!("history-create-{kind}"),
    );
    fixture.move_file("a", "b", b"new");
    let child_id = dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap()
    .child_session_id()
    .clone();
    let (mut child, turn, attempt) =
        super::recovery::start_child(&fixture.database, &fixture.checkpoint_id, &child_id);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute_move(
            &mut child,
            &fixture.cas,
            &fixture.workspace,
            &child_id,
            &turn,
            &attempt,
            "b",
            "a",
            b"new",
            Some(ManagedWriteStage::MutationFinalizedDurable),
            |kind| format!("{}:rewind:{kind}:1", child_id.as_str()),
        );
    }))
    .expect_err("the inverse move should stop before recording its outcome");
    let record = &child.projection().managed_mutations()[0];
    assert_eq!(
        child.managed_mutation_status(record.mutation_id()),
        Some(ManagedMutationStatus::Finalized)
    );
    let call = &child.projection().current_attempt().unwrap().tool_calls()[0];
    assert!(call.committed_outcome().is_none());
    drop(child);

    let preview = fixture.cli(&root, &["--json"]);
    assert!(preview.status.success(), "{preview:?}");
    let plan: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(plan["existing_child_session_id"], child_id.as_str());
    assert_eq!(plan["changes"].as_array().unwrap().len(), 1);
    assert_eq!(plan["changes"][0]["operation"], "delete");
    assert_eq!(plan["changes"][0]["path"], "a");
    let token = plan["preview_id"].as_str().unwrap();

    let source = root.join("a");
    let original = fs::metadata(&source).unwrap();
    let copy = root.join("copy");
    fs::copy(&source, &copy).unwrap();
    fs::rename(copy, &source).unwrap();
    let replacement = fs::metadata(&source).unwrap();
    assert_eq!(original.mode(), replacement.mode());
    assert_ne!(original.ino(), replacement.ino());

    let apply = fixture.cli(&root, &["--json", "--apply", "--confirm-scope", token]);
    assert_eq!(apply.status.code(), Some(4), "{apply:?}");
    assert_eq!(fs::read(&source).unwrap(), b"new");
    assert_eq!(fs::metadata(&source).unwrap().ino(), replacement.ino());
    assert!(!root.join("b").exists());
}
