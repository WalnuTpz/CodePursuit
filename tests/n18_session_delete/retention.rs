use super::*;

#[test]
fn interrupted_delete_keeps_shared_draft_and_prior_backup_but_reclaims_private_data() {
    let DirectReviewChildFixture {
        fixture,
        database,
        parent,
        child_database,
        parent_config: config,
        ..
    } = direct_review_child_fixture("retention");
    let cas = sibling_cas(&database);
    let mut target = SqliteRuntimeJournal::open(&database, parent.clone()).unwrap();
    target.bind_cas_root(&cas).unwrap();
    let shared = target
        .create_input_material(&cas, "shared", "shared bytes")
        .unwrap();
    let attachment = InputAttachmentSelection::material(
        InputAttachmentPath::material("shared", 1).unwrap(),
        shared.source_blob.clone(),
        0.."shared bytes".len(),
    )
    .unwrap();
    let survivor_id = SessionId::new("retained").unwrap();
    let mut survivor =
        SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap();
    survivor
        .save_input_draft("keep".to_owned(), vec![attachment.clone()])
        .unwrap();
    drop(survivor);
    let preview = || {
        let result = report(&run_delete(&config, &["--preview", parent.as_str()]));
        assert_eq!(result["status"], "preview", "{result}");
        result
    };
    let apply = |snapshot: &Value| {
        report(&run_delete(
            &config,
            &[
                "--apply",
                "--confirm-scope",
                snapshot["scope_token"].as_str().unwrap(),
                "--discard-unresolved",
                parent.as_str(),
            ],
        ))
    };
    let first = preview();
    assert_eq!(first["cas_candidates"], 0);
    assert_eq!(preview()["scope_token"], first["scope_token"]);
    assert!(child_database.exists());
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&database)
            .unwrap()
            .is_none()
    );

    let private = target
        .create_input_material(&cas, "private", "private bytes")
        .unwrap();
    drop(target);
    assert_eq!(apply(&first)["status"], "blocked");
    let fresh = preview();
    assert_eq!(fresh["cas_candidates"], 1);
    let saved = fixture.path().join("before-deletion");
    backup_data(&config, &saved).unwrap();

    let objects = cas.join("objects");
    let private_path = objects.join(private.source_blob.digest().to_lower_hex());
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o500)).unwrap();
    let interrupted = apply(&fresh);
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(interrupted["status"], "cleanup_pending", "{interrupted}");
    assert_eq!(session_ids(&database), vec![survivor_id.clone()]);
    assert!(private_path.exists());
    let check_survivor = || {
        let open = SqliteRuntimeJournal::open(&database, survivor_id.clone()).unwrap();
        let draft = open.input_draft().unwrap().unwrap();
        assert_eq!(draft.input, "keep");
        assert_eq!(draft.attachments, std::slice::from_ref(&attachment));
        assert_eq!(
            open.read_cas_blob(&cas, &shared.source_blob).unwrap(),
            b"shared bytes"
        );
    };
    check_survivor();
    let retry = report(&run_delete(&config, &["--retry"]));
    assert_eq!(retry["status"], "deleted", "{retry}");
    assert!(!child_database.exists());
    assert!(!private_path.exists());
    check_survivor();

    let restored = fixture.path().join("restored");
    restore_data(&saved, &restored).unwrap();
    let copy = restored.join("data/runtime.db");
    let original = SqliteRuntimeJournal::open(&copy, parent).unwrap();
    assert_eq!(
        original
            .read_cas_blob(sibling_cas(&copy), &private.source_blob)
            .unwrap(),
        b"private bytes"
    );
    assert!(
        copy.with_added_extension("research-data")
            .join(child_database.file_name().unwrap())
            .is_file()
    );
}

fn check_retry_preserves_late_draft(config: &Path, child_path: &Path, child: &SessionId) {
    let mut journal = SqliteRuntimeJournal::open(child_path, child.clone()).unwrap();
    journal
        .save_input_draft("new work".to_owned(), Vec::new())
        .unwrap();
    drop(journal);

    for _ in 0..2 {
        let output = run_delete(config, &["--retry"]);
        let retry = report(&output);
        assert_eq!(output.status.code(), Some(4), "{retry}");
        assert_eq!(retry["status"], "cleanup_pending", "{retry}");
        let journal = SqliteRuntimeJournal::open(child_path, child.clone()).unwrap();
        assert_eq!(journal.input_draft().unwrap().unwrap().input, "new work");
    }
}

fn committed_review_delete() -> DirectReviewChildFixture {
    let case = direct_review_child_fixture("changed-on-retry");
    let scope = SqliteRuntimeJournal::delete_scope(&case.database, &case.parent).unwrap();
    let child = SqliteRuntimeJournal::delete_child_scope(
        &case.child_database,
        DeleteChildKind::Research,
        &case.child_id,
        &case.parent,
    )
    .unwrap();
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[child]).unwrap();
    SqliteRuntimeJournal::apply_session_delete(
        &case.database,
        &case.parent,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();

    case
}

#[test]
fn retry_keeps_new_child_draft_after_parent_commit() {
    let case = committed_review_delete();
    check_retry_preserves_late_draft(&case.parent_config, &case.child_database, &case.child_id);
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&case.database)
            .unwrap()
            .is_some()
    );
}

#[test]
fn retry_keeps_coding_workspace_with_new_child_draft() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    let database = fixture.database();
    let config = fixture.config(&database, &coding.parent);
    commit_coding_delete(&database, &coding);

    check_retry_preserves_late_draft(&config, &coding.child_database, &coding.child);
    assert!(coding.workspace.is_dir());
}

#[test]
fn retry_preserves_unverified_sidecars_when_child_is_missing() {
    let case = committed_review_delete();
    let kept = case.fixture.path().join("kept.db");
    fs::rename(&case.child_database, &kept).unwrap();
    for ext in ["db-shm", "db-wal"] {
        let file = case.child_database.with_extension(ext);
        if file.try_exists().unwrap() {
            fs::rename(file, kept.with_extension(ext)).unwrap();
        }
    }
    let journal = case.child_database.with_extension("db-journal");
    let wal = case.child_database.with_extension("db-wal");
    fs::write(&journal, b"independent journal").unwrap();
    std::os::unix::fs::symlink(&kept, &wal).unwrap();
    let retry = report(&run_delete(&case.parent_config, &["--retry"]));
    assert_eq!(retry["status"], "cleanup_pending", "{retry}");
    assert_eq!(fs::read(&journal).unwrap(), b"independent journal");
    assert_eq!(fs::read_link(&wal).unwrap(), kept);
    fs::rename(&journal, case.fixture.path().join("saved-journal")).unwrap();
    fs::remove_file(&wal).unwrap();
    let retry = report(&run_delete(&case.parent_config, &["--retry"]));
    assert_eq!(retry["status"], "deleted", "{retry}");
}

#[test]
fn retry_preserves_renamed_child() {
    let case = committed_review_delete();
    let open = || SqliteRuntimeJournal::open(&case.child_database, case.child_id.clone()).unwrap();
    open().set_session_name(Some("retain these notes")).unwrap();
    let retry = report(&run_delete(&case.parent_config, &["--retry"]));
    assert_eq!(retry["status"], "cleanup_pending", "{retry}");
    open().set_session_name(None).unwrap();
    let retry = report(&run_delete(&case.parent_config, &["--retry"]));
    assert_eq!(retry["status"], "deleted", "{retry}");
}

#[test]
fn retry_preserves_new_child_store_with_unqueued_attachment() {
    let case = committed_review_delete();
    let mut child =
        SqliteRuntimeJournal::open(&case.child_database, case.child_id.clone()).unwrap();
    let cas = sibling_cas(&case.child_database);
    child.bind_cas_root(&cas).unwrap();
    let input = MutationBlobInput::new(
        b"new work".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let blob = child.publish_input_attachment(&cas, &input).unwrap();
    drop(child);
    let retry = report(&run_delete(&case.parent_config, &["--retry"]));
    assert_eq!(retry["status"], "cleanup_pending", "{retry}");
    assert!(case.child_database.is_file());
    assert_eq!(
        fs::read(cas.join("objects").join(blob.digest().to_lower_hex())).unwrap(),
        b"new work"
    );
}
