use codepursuit_core::{
    AccountProfileIdentity, CasSensitivity, InputAttachment, InputAttachmentPath,
    InputAttachmentSelection, InputConsumption, PlatformFileIdentityV1, ProviderApiSurfaceV1,
    ProviderEndpointV1, ProviderKind, ProviderModelIdentity, ProviderTargetV1,
    ProviderTransportOptionsFingerprint, WorkspaceRootBindingV1,
};
use codepursuit_protocol::{
    CheckpointId, CommandId, Revision, SessionId, ToolOutputStream, TurnId, WorkspaceId,
};
use codepursuit_storage::{
    BackgroundProcessTaskSpec, BackgroundProcessTaskState, DeleteCasCandidate, DeleteChildRef,
    FollowUpQueueKind, InputAttempt, InputSubmission, MutationBlobInput, RecoveredInput,
    RecoveredInputState, RecoveryEditSnapshot, SessionDeletePreview, SessionDescriptor,
    SqliteJournalError, SqliteRuntimeJournal, backup_database, unlink_bound_cas_candidate,
    validate_database_backup,
};
use tempfile::TempDir;

fn session_id(value: &str) -> SessionId {
    SessionId::new(value.to_owned()).unwrap()
}

fn descriptor() -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
        ),
        "{}",
    )
    .unwrap()
}

fn background_spec(task_id: &str) -> BackgroundProcessTaskSpec {
    BackgroundProcessTaskSpec {
        task_id: task_id.to_owned(),
        turn_id: format!("{task_id}-turn"),
        attempt_id: format!("{task_id}-attempt"),
        tool_call_id: format!("{task_id}-call"),
        effect_id: format!("{task_id}-effect"),
        intent_digest: format!("{task_id}-intent"),
        program: "true".to_owned(),
        cwd: None,
        sandbox_level: "strong".to_owned(),
        filesystem_scope: "none".to_owned(),
        network_scope: "denied".to_owned(),
        timeout_ms: 1_000,
    }
}

#[test]
fn submission_capture_is_in_backup_delete_references_and_expected_base() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("submission-delete.db");
    let backup = directory.path().join("submission-backup.db");
    let cas_root = directory.path().join("cas");
    let target_id = session_id("submission-delete-target");
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.bind_session_descriptor(&descriptor()).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let canonical_blob = MutationBlobInput::new(
        b"canonical capture".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let submission_blob = MutationBlobInput::new(
        b"new attempt capture".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let canonical_ref = target
        .publish_input_attachment(&cas_root, &canonical_blob)
        .unwrap();
    let submission_ref = target
        .publish_input_attachment(&cas_root, &submission_blob)
        .unwrap();
    let original = RecoveredInput {
        recovery_id: "submission-delete-input".to_owned(),
        version: 1,
        input: "input".to_owned(),
        attachments: Vec::new(),
        captured_attachments: vec![
            InputAttachment::new(
                InputAttachmentPath::new("canonical.txt").unwrap(),
                canonical_ref.clone(),
            )
            .unwrap(),
        ],
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Guidance {
            command_id: CommandId::new("old-command").unwrap(),
            turn_id: TurnId::new("old-turn").unwrap(),
        },
        reason: Some("old failure".to_owned()),
    };
    let mut submission = InputSubmission {
        attempt: InputAttempt::Enqueue {
            queue_id: "new-queue".to_owned(),
        },
        source: None,
        state: RecoveredInputState::Pending,
        reason: None,
        captured_attachments: vec![
            InputAttachment::new(
                InputAttachmentPath::new("submission.txt").unwrap(),
                submission_ref.clone(),
            )
            .unwrap(),
        ],
    };
    let pending = target.reserve_input(&original, &submission).unwrap();
    assert_eq!(
        pending,
        InputConsumption::Pending {
            recovery_id: original.recovery_id.clone(),
            version: original.version
        }
    );
    backup_database(&database, &backup).unwrap();
    assert_eq!(
        validate_database_backup(&backup, &cas_root).unwrap().blobs,
        2
    );
    let restored = SqliteRuntimeJournal::open(&backup, target_id.clone()).unwrap();
    assert_eq!(
        restored.read_cas_blob(&cas_root, &canonical_ref).unwrap(),
        b"canonical capture"
    );
    assert_eq!(
        restored.read_cas_blob(&cas_root, &submission_ref).unwrap(),
        b"new attempt capture"
    );
    drop(restored);
    let stale = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(stale.scope.reclaimable_blobs.len(), 2);
    submission.state = RecoveredInputState::Rejected;
    submission.reason = Some("capture finished but enqueue failed".to_owned());
    target
        .update_input_submission(&original.recovery_id, original.version, &submission)
        .unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::apply_session_delete(
            &database,
            &target_id,
            &stale.children,
            &stale.scope_token,
            false
        ),
        Err(SqliteJournalError::SessionDeleteScopeStale)
    ));
    drop(target);
    let preview = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(preview.scope.reclaimable_blobs.len(), 2);
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    assert_eq!(pending.cas_candidates.len(), 2);
}

#[test]
fn recovery_edits_are_part_of_delete_scope_and_survivor_cas_references() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("delete-recovery-edit.db");
    let cas_root = directory.path().join("cas");
    let target_id = session_id("delete-edit-target");
    let survivor_id = session_id("delete-edit-survivor");
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let material = target
        .create_input_material(&cas_root, "shared", "shared material")
        .unwrap();
    let mut survivor =
        SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap();
    let make_original = |name: &str| RecoveredInput {
        recovery_id: name.to_owned(),
        version: 1,
        input: "original".to_owned(),
        attachments: Vec::new(),
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Guidance {
            command_id: CommandId::new(format!("{name}-command")).unwrap(),
            turn_id: TurnId::new(format!("{name}-turn")).unwrap(),
        },
        reason: None,
    };
    let target_original = make_original("target-original");
    let mut target_edit = RecoveryEditSnapshot {
        recovery_id: target_original.recovery_id.clone(),
        base_version: 1,
        edit_version: 1,
        input: "target edit".to_owned(),
        attachments: Vec::new(),
    };
    target
        .save_recovery_edit(&target_original, &target_edit)
        .unwrap();
    let survivor_original = make_original("survivor-original");
    let survivor_edit = RecoveryEditSnapshot {
        recovery_id: survivor_original.recovery_id.clone(),
        base_version: 1,
        edit_version: 1,
        input: "survivor edit".to_owned(),
        attachments: vec![
            InputAttachmentSelection::material(
                InputAttachmentPath::material("shared", 1).unwrap(),
                material.source_blob.clone(),
                0.."shared material".len(),
            )
            .unwrap(),
        ],
    };
    survivor
        .save_recovery_edit(&survivor_original, &survivor_edit)
        .unwrap();
    let stale = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(
        stale.scope.record_counts.get("session_recovery_edits"),
        Some(&1)
    );
    assert!(stale.scope.reclaimable_blobs.is_empty());
    target_edit.edit_version += 1;
    target_edit.input.push('!');
    target
        .save_recovery_edit(&target_original, &target_edit)
        .unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::apply_session_delete(
            &database,
            &target_id,
            &stale.children,
            &stale.scope_token,
            false
        ),
        Err(SqliteJournalError::SessionDeleteScopeStale)
    ));
    drop(target);
    drop(survivor);
    let preview = preview_delete(&database, &target_id, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
        .unwrap();
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
    let survivor = SqliteRuntimeJournal::open(&database, survivor_id).unwrap();
    assert_eq!(survivor.recovery_edit().unwrap(), Some(survivor_edit));
    assert_eq!(
        survivor
            .read_cas_blob(&cas_root, &material.source_blob)
            .unwrap(),
        b"shared material"
    );
    validate_database_backup(&database, &cas_root).unwrap();
}

#[test]
fn material_rows_participate_in_delete_scope_and_surviving_selections_keep_blobs() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("delete-materials.db");
    let cas_root = directory.path().join("cas");
    let target_id = session_id("delete-material-target");
    let survivor_id = session_id("delete-material-survivor");
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let shared = target
        .create_input_material(&cas_root, "shared", "first 中 text")
        .unwrap();
    let mut survivor =
        SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap();
    let selection = InputAttachmentSelection::material(
        InputAttachmentPath::material("shared", 1).unwrap(),
        shared.source_blob.clone(),
        0.."first 中 text".len(),
    )
    .unwrap();
    survivor
        .save_input_draft("keep".to_owned(), vec![selection.clone()])
        .unwrap();
    let stale = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(
        stale.scope.record_counts.get("session_input_materials"),
        Some(&1)
    );
    assert!(stale.scope.reclaimable_blobs.is_empty());
    let private = target
        .create_input_material(&cas_root, "private", "private source")
        .unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::apply_session_delete(
            &database,
            &target_id,
            &stale.children,
            &stale.scope_token,
            false
        ),
        Err(SqliteJournalError::SessionDeleteScopeStale)
    ));
    drop(target);
    drop(survivor);
    let preview = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(
        preview.scope.record_counts.get("session_input_materials"),
        Some(&2)
    );
    assert_eq!(preview.scope.reclaimable_blobs.len(), 1);
    assert_eq!(
        preview.scope.reclaimable_blobs[0].digest,
        private.source_blob.digest().to_lower_hex()
    );
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
        .unwrap();
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
    let survivor = SqliteRuntimeJournal::open(&database, survivor_id).unwrap();
    assert_eq!(
        survivor.input_draft().unwrap().unwrap().attachments,
        vec![selection]
    );
    assert_eq!(
        survivor
            .read_cas_blob(&cas_root, &shared.source_blob)
            .unwrap(),
        b"first \xe4\xb8\xad text"
    );
    validate_database_backup(&database, &cas_root).unwrap();
}

fn preview_delete(
    database: &std::path::Path,
    target: &SessionId,
    children: &[DeleteChildRef],
) -> Result<SessionDeletePreview, SqliteJournalError> {
    let scope = SqliteRuntimeJournal::delete_scope(database, target)?;
    SqliteRuntimeJournal::preview_session_delete(scope, children)
}

fn create_pending_cas_cleanup(
    directory: &TempDir,
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let database = directory.path().join(format!("{name}.db"));
    let cas_root = directory.path().join(format!("{name}.db.cas"));
    let target_id = session_id(&format!("{name}-target"));
    let mut journal = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal
        .prepare_background_process_task(&background_spec(&format!("{name}-task")))
        .unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let bytes = b"pending cleanup output";
    let output = store
        .publish(ToolOutputStream::Stdout, bytes, bytes.len() as u64, 0)
        .unwrap();
    journal
        .record_background_process_task_terminal(
            &format!("{name}-task"),
            BackgroundProcessTaskState::Exited,
            Some(r#"{"state":"exited"}"#),
            &[output],
        )
        .unwrap();
    drop(journal);

    let preview = preview_delete(&database, &target_id, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    assert_eq!(pending.cas_candidates.len(), 1);
    (database, cas_root, pending.operation_id)
}

#[test]
fn scope_counts_only_selected_descendants_and_requires_explicit_unresolved_discard() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("delete-scope.db");
    let parent_id = session_id("delete-scope-parent");
    let child_id = session_id("delete-scope-child");
    let survivor_id = session_id("delete-scope-survivor");
    let workspace = WorkspaceRootBindingV1::new(
        WorkspaceId::new("delete-scope-workspace").unwrap(),
        PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
    );

    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    parent
        .create_checkpoint(
            CheckpointId::new("delete-scope-checkpoint").unwrap(),
            Revision(0),
        )
        .unwrap();
    drop(parent);
    let mut child = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        CheckpointId::new("delete-scope-checkpoint").unwrap(),
        child_id.clone(),
    )
    .unwrap();
    child
        .prepare_background_process_task(&background_spec("delete-scope-process"))
        .unwrap();
    drop(child);
    drop(SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap());

    let preview = preview_delete(&database, &parent_id, &[]).unwrap();
    assert_eq!(preview.scope.selected_sessions.len(), 2);
    assert_eq!(
        preview.scope.record_counts.get("runtime_sessions"),
        Some(&2)
    );
    assert_eq!(
        preview
            .unresolved
            .iter()
            .map(|item| item.count)
            .sum::<u64>(),
        1
    );

    let mut child = SqliteRuntimeJournal::open(&database, child_id.clone()).unwrap();
    child
        .save_input_draft("draft one".to_owned(), Vec::new())
        .unwrap();
    drop(child);
    let stale = preview_delete(&database, &parent_id, &[]).unwrap();
    let mut child = SqliteRuntimeJournal::open(&database, child_id.clone()).unwrap();
    child
        .save_input_draft("draft two".to_owned(), Vec::new())
        .unwrap();
    drop(child);
    assert!(matches!(
        SqliteRuntimeJournal::apply_session_delete(
            &database,
            &parent_id,
            &stale.children,
            &stale.scope_token,
            true,
        ),
        Err(SqliteJournalError::SessionDeleteScopeStale)
    ));

    let current = preview_delete(&database, &parent_id, &[]).unwrap();
    let fresh_scope = SqliteRuntimeJournal::delete_scope(&database, &parent_id).unwrap();
    assert_eq!(
        fresh_scope.selected_sessions,
        current.scope.selected_sessions
    );
    assert_eq!(
        fresh_scope.selected_child_refs,
        current.scope.selected_child_refs
    );
    assert_eq!(
        fresh_scope.surviving_child_refs,
        current.scope.surviving_child_refs
    );
    assert_eq!(
        fresh_scope.reclaimable_blobs,
        current.scope.reclaimable_blobs
    );
    assert_eq!(fresh_scope.unresolved, current.scope.unresolved);
    assert_eq!(fresh_scope.record_counts, current.scope.record_counts);
    assert_eq!(fresh_scope.scope_token, current.scope.scope_token);
    assert!(current.scope.selected_child_refs.is_empty());
    assert!(current.scope.surviving_child_refs.is_empty());
    let blocked = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &parent_id,
        &current.children,
        &current.scope_token,
        false,
    );
    assert!(
        matches!(
            blocked,
            Err(SqliteJournalError::SessionDeleteHasUnresolvedWork { count: 1 })
        ),
        "expected unresolved blocker, got {blocked:?}"
    );

    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &parent_id,
        &current.children,
        &current.scope_token,
        true,
    )
    .unwrap();
    assert_eq!(pending.deleted_sessions, vec![child_id, parent_id]);
    assert_eq!(
        SqliteRuntimeJournal::pending_session_delete(&database)
            .unwrap()
            .unwrap()
            .operation_id,
        pending.operation_id
    );
    validate_database_backup(
        &database,
        &directory.path().join("backup-with-pending-delete.cas"),
    )
    .unwrap();
    let remaining = SqliteRuntimeJournal::list_sessions(&database).unwrap();
    assert_eq!(
        remaining
            .iter()
            .map(|entry| entry.session_id().clone())
            .collect::<Vec<_>>(),
        vec![survivor_id]
    );

    let progress = SqliteRuntimeJournal::retry_session_delete_cas(
        &database,
        directory.path().join("missing-cas"),
        &pending.operation_id,
    )
    .unwrap();
    assert!(!progress.pending);
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&database)
            .unwrap()
            .is_none()
    );
}

#[test]
fn retry_keeps_a_candidate_that_a_survivor_references_after_logical_delete() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("delete-cas-recheck.db");
    let cas_root = directory.path().join("delete-cas-recheck.db.cas");
    let target_id = session_id("delete-cas-target");
    let survivor_id = session_id("delete-cas-survivor");
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let output_store = target.tool_output_store(&cas_root).unwrap();
    target
        .prepare_background_process_task(&background_spec("delete-cas-target-task"))
        .unwrap();
    let bytes = b"shared output";
    let reference = output_store
        .publish(ToolOutputStream::Stdout, bytes, bytes.len() as u64, 0)
        .unwrap();
    target
        .record_background_process_task_terminal(
            "delete-cas-target-task",
            BackgroundProcessTaskState::Exited,
            Some(r#"{"state":"exited"}"#),
            std::slice::from_ref(&reference),
        )
        .unwrap();
    drop(target);
    drop(SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap());

    let preview = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(preview.scope.reclaimable_blobs.len(), 1);
    let digest = preview.scope.reclaimable_blobs[0].digest.clone();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    assert_eq!(pending.cas_candidates.len(), 1);

    let mut survivor = SqliteRuntimeJournal::open(&database, survivor_id).unwrap();
    survivor
        .prepare_background_process_task(&background_spec("delete-cas-survivor-task"))
        .unwrap();
    let output_store = survivor.tool_output_store(&cas_root).unwrap();
    let reference = output_store
        .publish(ToolOutputStream::Stdout, bytes, bytes.len() as u64, 0)
        .unwrap();
    survivor
        .record_background_process_task_terminal(
            "delete-cas-survivor-task",
            BackgroundProcessTaskState::Exited,
            Some(r#"{"state":"exited"}"#),
            &[reference],
        )
        .unwrap();

    let progress =
        SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
            .unwrap();
    assert_eq!(progress.retained_blobs, 1);
    assert!(cas_root.join("objects").join(&digest).is_file());
    assert!(!progress.pending);
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
}

#[test]
fn retry_syncs_missing_cas_namespaces_and_counts_pending_candidates() {
    let directory = TempDir::new().unwrap();
    for (name, remove_root) in [("missing-objects", false), ("missing-root", true)] {
        let (database, cas_root, operation_id) = create_pending_cas_cleanup(&directory, name);
        if remove_root {
            std::fs::remove_dir_all(&cas_root).unwrap();
        } else {
            std::fs::remove_dir_all(cas_root.join("objects")).unwrap();
        }
        let progress =
            SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &operation_id)
                .unwrap();
        assert_eq!(progress.missing_blobs, 1, "{name}");
        assert_eq!(progress.removed_blobs, 0, "{name}");
        assert!(!progress.pending, "{name}");
        SqliteRuntimeJournal::finish_pending_session_delete(&database, &operation_id).unwrap();
    }
}

#[test]
fn zero_byte_attachment_candidate_remains_retryable_in_pending_record() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("zero-byte-attachment.db");
    let cas_root = directory.path().join("zero-byte-attachment.db.cas");
    let target_id = session_id("zero-byte-attachment-target");
    let mut journal = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let empty_blob =
        MutationBlobInput::new(Vec::new(), "text/plain", CasSensitivity::Workspace).unwrap();
    let empty_reference = journal
        .publish_input_attachment(&cas_root, &empty_blob)
        .unwrap();
    let attachment_path = InputAttachmentPath::new("empty.txt").unwrap();
    let captured = InputAttachment::new(attachment_path.clone(), empty_reference).unwrap();
    journal
        .enqueue_follow_up(
            "keep empty attachment".to_owned(),
            vec![InputAttachmentSelection::whole_file(attachment_path)],
            vec![captured],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);

    let preview = preview_delete(&database, &target_id, &[]).unwrap();
    assert_eq!(preview.scope.reclaimable_blobs.len(), 1);
    assert_eq!(preview.scope.reclaimable_blobs[0].size_bytes, 0);
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    assert_eq!(pending.cas_candidates.len(), 1);
    assert_eq!(pending.cas_candidates[0].size_bytes, 0);
    assert_eq!(
        SqliteRuntimeJournal::pending_session_delete(&database)
            .unwrap()
            .unwrap()
            .cas_candidates[0]
            .size_bytes,
        0
    );

    std::fs::remove_dir_all(&cas_root).unwrap();
    let progress =
        SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
            .unwrap();
    assert_eq!(progress.missing_blobs, 1);
    assert!(!progress.pending);
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
}

#[test]
fn background_process_output_is_a_durable_cas_reference_for_backup_validation() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("process-output-reference.db");
    let cas_root = directory.path().join("process-output-reference.db.cas");
    let mut journal =
        SqliteRuntimeJournal::create(&database, session_id("process-output-reference-session"))
            .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal
        .prepare_background_process_task(&background_spec("process-output-reference-task"))
        .unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let output = store
        .publish(ToolOutputStream::Stdout, b"durable output", 14, 0)
        .unwrap();
    journal
        .record_background_process_task_terminal(
            "process-output-reference-task",
            BackgroundProcessTaskState::Exited,
            Some(r#"{"state":"exited"}"#),
            std::slice::from_ref(&output),
        )
        .unwrap();
    drop(journal);

    std::fs::remove_file(cas_root.join("objects").join(&output.digest)).unwrap();
    assert!(validate_database_backup(&database, &cas_root).is_err());
}

#[test]
fn child_cas_unlink_treats_an_already_missing_store_as_complete() {
    let directory = TempDir::new().unwrap();
    let candidate = DeleteCasCandidate {
        digest: "0".repeat(64),
        size_bytes: 1,
    };
    assert!(
        !unlink_bound_cas_candidate(
            directory.path().join("already-removed.cas"),
            &"1".repeat(64),
            &"2".repeat(64),
            &candidate,
        )
        .unwrap()
    );

    let removed_child_root = directory.path().join(".research");
    std::fs::create_dir(&removed_child_root).unwrap();
    let removed_cas_root = removed_child_root.join("research-child.db.cas");
    std::fs::remove_dir(&removed_child_root).unwrap();
    assert!(
        !unlink_bound_cas_candidate(
            &removed_cas_root,
            &"1".repeat(64),
            &"2".repeat(64),
            &candidate,
        )
        .unwrap()
    );

    let database = directory.path().join("child-cas-bound.db");
    let cas_root = directory.path().join("child-cas-bound.db.cas");
    let mut journal =
        SqliteRuntimeJournal::create(&database, session_id("child-cas-bound-session")).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    drop(journal);
    let child_database = SqliteRuntimeJournal::inspect_delete_child_database(&database).unwrap();
    let database_id = child_database.database_id;
    let store_id = child_database.cas_store_id.unwrap();
    std::fs::remove_dir(cas_root.join("objects")).unwrap();
    assert!(!unlink_bound_cas_candidate(&cas_root, &database_id, &store_id, &candidate).unwrap());
}
