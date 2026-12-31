use codepursuit::{DataBackupError, Product, ProductConfig, backup_data, restore_data};
use codepursuit_core::{
    AccountProfileIdentity, CasSensitivity, InputAttachment, InputAttachmentPath,
    InputAttachmentSelection, InputConsumption, ProviderApiSurfaceV1, ProviderEndpointV1,
    ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
};
use codepursuit_platform::ManagedWorkspace;
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{CommandId, SessionId, TurnId, WorkspaceId};
use codepursuit_storage::{
    BackgroundCodingFileIdentity, BackgroundCodingMaterializationPolicy,
    BackgroundCodingObjectFormat, BackgroundCodingRootSpec, BackgroundCodingTaskSpec,
    BackgroundCodingTaskState, BackgroundResearchTaskSpec, BackgroundResearchTaskState,
    FollowUpQueueKind, InputAttempt, InputSubmission, MutationBlobInput, RecoveredInput,
    RecoveredInputState, RecoveryEditSnapshot, SessionDescriptor, SqliteJournalError,
    SqliteRuntimeJournal,
};
use serde_json::json;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-n18-backup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn descriptor() -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "n18-destination").unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
            ProviderModelIdentity::new("n18-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("n18-transport").unwrap(),
        ),
        "{\"temperature\":0}",
    )
    .unwrap()
}

fn write_config(path: &Path, database: &Path, workspace: &Path, session: &SessionId) {
    let config = json!({
        "schema_version": 2,
        "database_path": database,
        "workspace_root": workspace,
        "session_id": session,
        "workspace_id": "n18-backup-workspace",
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "n18-config-destination",
            "api_revision": "2026-08-24",
            "model": "n18-config-model",
            "transport_options_fingerprint": "n18-config-transport",
            "credential_env": "CODEPURSUIT_N18_UNUSED_CREDENTIAL"
        },
        "builtin_policy": "coding",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": { "expires_at_unix_ms": u64::MAX }
    });
    fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

fn seed_database(
    database: &Path,
    session: SessionId,
    workspace: &ManagedWorkspace,
    content: &[u8],
    draft: bool,
) {
    seed_database_with_descriptor(database, session, workspace, &descriptor(), content, draft);
}

fn seed_database_with_descriptor(
    database: &Path,
    session: SessionId,
    workspace: &ManagedWorkspace,
    descriptor: &SessionDescriptor,
    content: &[u8],
    draft: bool,
) {
    let cas = sibling_cas(database);
    let mut journal = SqliteRuntimeJournal::create(database, session).unwrap();
    journal.bind_workspace_root(workspace.binding()).unwrap();
    journal.bind_session_descriptor(descriptor).unwrap();
    journal.bind_cas_root(&cas).unwrap();

    let path = InputAttachmentPath::new("notes.txt").unwrap();
    let selection = InputAttachmentSelection::whole_file(path.clone());
    let input =
        MutationBlobInput::new(content.to_vec(), "text/plain", CasSensitivity::Workspace).unwrap();
    let reference = journal.publish_input_attachment(&cas, &input).unwrap();
    let captured = InputAttachment::new(path, reference).unwrap();
    journal
        .enqueue_follow_up(
            "queued task with a captured attachment".to_owned(),
            vec![selection.clone()],
            vec![captured],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    if draft {
        journal
            .save_input_draft("unsent draft remains local".to_owned(), vec![selection])
            .unwrap();
    }
}

fn sibling_cas(database: &Path) -> PathBuf {
    let mut name = database.file_name().unwrap().to_os_string();
    name.push(".cas");
    database.with_file_name(name)
}

fn owner_lock_path(database: &Path) -> PathBuf {
    let mut name = database.file_name().unwrap().to_os_string();
    name.push(".owner.lock");
    database.with_file_name(name)
}

struct RestorePermissions<'a> {
    path: &'a Path,
    original: fs::Permissions,
}

impl Drop for RestorePermissions<'_> {
    fn drop(&mut self) {
        fs::set_permissions(self.path, self.original.clone()).unwrap();
    }
}

fn assert_published_durability_unknown(error: &DataBackupError, output: &Path, parent: &Path) {
    let typed_source = match error {
        DataBackupError::PublishedDurabilityUnknown {
            output: observed_output,
            parent: observed_parent,
            source,
        } => {
            assert_eq!(observed_output.as_path(), output);
            assert_eq!(observed_parent.as_path(), parent);
            source
        }
        other => panic!("expected published output with unconfirmed durability: {other:?}"),
    };
    let source = std::error::Error::source(error)
        .unwrap()
        .downcast_ref::<std::io::Error>()
        .unwrap();
    assert!(std::ptr::eq(source, typed_source));
    assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(
        source.raw_os_error(),
        Some(rustix::io::Errno::ACCESS.raw_os_error())
    );
    let diagnostic = error.to_string();
    let output = output.to_str().unwrap();
    assert!(
        diagnostic.contains(output),
        "diagnostic must identify the published destination: {diagnostic}"
    );
    assert!(
        diagnostic
            .replacen(output, "", 1)
            .contains(parent.to_str().unwrap()),
        "diagnostic must identify the parent separately: {diagnostic}"
    );
    assert!(diagnostic.contains("published"), "{diagnostic}");
    assert!(diagnostic.contains("durability"), "{diagnostic}");
    assert!(diagnostic.contains("not confirmed"), "{diagnostic}");
    assert!(diagnostic.contains(&source.to_string()), "{diagnostic}");
}

#[test]
fn backup_reports_published_output_when_parent_sync_is_denied() {
    const CONTENT: &[u8] = b"original queued attachment for backup";
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::write(workspace_root.join("notes.txt"), CONTENT).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();
    let database = directory.path().join("main.db");
    let session = SessionId::new("n18-backup-publish-denied").unwrap();
    seed_database(&database, session.clone(), &workspace, CONTENT, true);
    let config = directory.path().join("config.json");
    write_config(&config, &database, &workspace_root, &session);
    let original_config = fs::read(&config).unwrap();

    let (original_draft, original_queue) = {
        let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
        let draft = journal.input_draft().unwrap().unwrap();
        let queue = journal.follow_up_queue().unwrap();
        assert_eq!(draft.input, "unsent draft remains local");
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].captured_attachments.len(), 1);
        assert_eq!(
            journal
                .read_cas_blob(
                    sibling_cas(&database),
                    queue[0].captured_attachments[0].blob(),
                )
                .unwrap(),
            CONTENT
        );
        (draft, queue)
    };

    let parent = directory.path().join("destination-parent");
    fs::create_dir(&parent).unwrap();
    let output = parent.join("archive");
    let restore_permissions = RestorePermissions {
        path: &parent,
        original: fs::metadata(&parent).unwrap().permissions(),
    };
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
    let error = backup_data(&config, &output).unwrap_err();
    drop(restore_permissions);

    assert!(output.is_dir(), "the destination was already published");
    assert_eq!(fs::read(&config).unwrap(), original_config);
    assert_eq!(fs::read(workspace_root.join("notes.txt")).unwrap(), CONTENT);
    let backup_config: serde_json::Value =
        serde_json::from_slice(&fs::read(output.join("source-config.json")).unwrap()).unwrap();
    assert_eq!(backup_config["database_path"].as_str(), database.to_str());
    assert_eq!(
        backup_config["workspace_root"].as_str(),
        workspace_root.to_str()
    );

    let backup_database = output.join("data/main.db");
    for observed_database in [&database, &backup_database] {
        let journal =
            SqliteRuntimeJournal::open_read_only(observed_database, session.clone()).unwrap();
        assert_eq!(
            journal.input_draft().unwrap().as_ref(),
            Some(&original_draft)
        );
        assert_eq!(journal.follow_up_queue().unwrap(), original_queue);
        assert_eq!(
            journal
                .read_cas_blob(
                    sibling_cas(observed_database),
                    original_queue[0].captured_attachments[0].blob(),
                )
                .unwrap(),
            CONTENT
        );
    }
    assert!(matches!(
        backup_data(&config, &output),
        Err(DataBackupError::DestinationExists(path)) if path == output
    ));

    assert_published_durability_unknown(&error, &output, &parent);
}

#[test]
fn restore_reports_published_output_when_parent_sync_is_denied() {
    const CONTENT: &[u8] = b"original queued attachment for restore";
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::write(workspace_root.join("notes.txt"), CONTENT).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();
    let database = directory.path().join("main.db");
    let session = SessionId::new("n18-restore-publish-denied").unwrap();
    seed_database(&database, session.clone(), &workspace, CONTENT, true);
    let config = directory.path().join("config.json");
    write_config(&config, &database, &workspace_root, &session);
    let original_config = fs::read(&config).unwrap();

    let backup = directory.path().join("backup");
    assert_eq!(backup_data(&config, &backup).unwrap().blobs, 1);
    let backup_config = backup.join("source-config.json");
    let original_backup_config = fs::read(&backup_config).unwrap();
    let backup_database = backup.join("data/main.db");
    let (original_draft, original_queue) = {
        let journal =
            SqliteRuntimeJournal::open_read_only(&backup_database, session.clone()).unwrap();
        let draft = journal.input_draft().unwrap().unwrap();
        let queue = journal.follow_up_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].captured_attachments.len(), 1);
        assert_eq!(
            journal
                .read_cas_blob(
                    sibling_cas(&backup_database),
                    queue[0].captured_attachments[0].blob(),
                )
                .unwrap(),
            CONTENT
        );
        (draft, queue)
    };

    let parent = directory.path().join("destination-parent");
    fs::create_dir(&parent).unwrap();
    let output = parent.join("restore");
    let restore_permissions = RestorePermissions {
        path: &parent,
        original: fs::metadata(&parent).unwrap().permissions(),
    };
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
    let error = restore_data(&backup, &output).unwrap_err();
    drop(restore_permissions);

    assert!(output.is_dir(), "the destination was already published");
    assert!(matches!(
        restore_data(&backup, &output),
        Err(DataBackupError::DestinationExists(path)) if path == output
    ));
    let fresh_output = parent.join("new-restore");
    let report = restore_data(&backup, &fresh_output).unwrap();
    assert_eq!(report.output, fresh_output);
    assert_eq!(report.config_path, fresh_output.join("config.json"));
    assert_eq!(report.blobs, 1);

    let output_database = output.join("data/main.db");
    let fresh_database = fresh_output.join("data/main.db");
    for destination in [&output, &fresh_output] {
        let expected_database = destination.join("data/main.db");
        let restored_config: serde_json::Value =
            serde_json::from_slice(&fs::read(destination.join("config.json")).unwrap()).unwrap();
        assert_eq!(
            restored_config["database_path"].as_str(),
            expected_database.to_str()
        );
    }
    for observed_database in [
        &database,
        &backup_database,
        &output_database,
        &fresh_database,
    ] {
        let journal =
            SqliteRuntimeJournal::open_read_only(observed_database, session.clone()).unwrap();
        assert_eq!(
            journal.input_draft().unwrap().as_ref(),
            Some(&original_draft)
        );
        assert_eq!(journal.follow_up_queue().unwrap(), original_queue);
        assert_eq!(
            journal
                .read_cas_blob(
                    sibling_cas(observed_database),
                    original_queue[0].captured_attachments[0].blob(),
                )
                .unwrap(),
            CONTENT
        );
    }
    assert_eq!(fs::read(&config).unwrap(), original_config);
    assert_eq!(fs::read(&backup_config).unwrap(), original_backup_config);
    assert_eq!(fs::read(workspace_root.join("notes.txt")).unwrap(), CONTENT);
    assert_published_durability_unknown(&error, &output, &parent);
}

#[test]
fn coding_root_backup_keeps_original_ownership_without_copying_the_workspace() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();
    let database = directory.path().join("main.db");
    let session = SessionId::new("coding-backup-parent").unwrap();
    seed_database(
        &database,
        session.clone(),
        &workspace,
        b"parent input",
        false,
    );
    let config = directory.path().join("config.json");
    write_config(&config, &database, &workspace_root, &session);
    let container = database.with_added_extension("coding-roots");
    let root_path = container.join("0123456789abcdef01234567.preparing");
    fs::create_dir(&container).unwrap();
    fs::create_dir(&root_path).unwrap();
    fs::write(
        root_path.join("original.txt"),
        b"original root remains here",
    )
    .unwrap();
    let identity = |path: &Path| {
        let metadata = fs::symlink_metadata(path).unwrap();
        BackgroundCodingFileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
            mode: u64::from(metadata.mode()),
            uid: u64::from(metadata.uid()),
        }
    };
    let root = BackgroundCodingRootSpec {
        child_session_id: "coding-0123456789abcdef01234567".into(),
        root_owner_task_id: "backup-task".into(),
        base_commit: "a".repeat(40),
        object_format: BackgroundCodingObjectFormat::Sha1,
        materialization_policy: BackgroundCodingMaterializationPolicy {
            autocrlf: "false".into(),
            eol: "lf".into(),
            safecrlf: "false".into(),
            check_roundtrip_encoding: "SHIFT-JIS".into(),
        },
        owner_container_path: container.to_str().unwrap().into(),
        owner_container_identity: identity(&container),
        workspace_id: "isolated-backup-root".into(),
        root_identity: identity(&root_path),
    };
    let task = BackgroundCodingTaskSpec {
        task_id: root.root_owner_task_id.clone(),
        child_session_id: root.child_session_id.clone(),
        turn_id: "parent-turn".into(),
        attempt_id: "parent-attempt".into(),
        tool_call_id: "parent-call".into(),
        effect_id: "parent-effect".into(),
        intent_digest: "parent-intent".into(),
        task: "implement in the isolated root".into(),
        acceptance: "check the isolated result".into(),
        model: "fixture".into(),
        effort: None,
        child_turn_id: "child-turn".into(),
        start_command_id: "child-start".into(),
        deadline_at_milliseconds: i64::MAX,
    };
    let mut journal = SqliteRuntimeJournal::open(&database, session.clone()).unwrap();
    journal
        .prepare_background_coding_task(&root, &task)
        .unwrap();
    let failed = journal
        .record_background_coding_task_terminal(
            &task.task_id,
            BackgroundCodingTaskState::Failed,
            r#"{"reason":"preparation did not start"}"#,
            None,
        )
        .unwrap();
    drop(journal);

    assert!(matches!(
        backup_data(&config, &container.join("nested-backup")),
        Err(DataBackupError::SourceOutputOverlap { .. })
    ));
    let backup = directory.path().join("backup");
    backup_data(&config, &backup).unwrap();
    assert!(!backup.join("data/main.db.coding-roots").exists());
    assert!(matches!(
        restore_data(&backup, &container.join("nested-restore")),
        Err(DataBackupError::SourceOutputOverlap { .. })
    ));
    let restored = directory.path().join("restored");
    restore_data(&backup, &restored).unwrap();
    let restored_database = restored.join("data/main.db");
    assert!(
        !restored_database
            .with_added_extension("coding-roots")
            .exists()
    );
    let restored_journal =
        SqliteRuntimeJournal::open_read_only(&restored_database, session).unwrap();
    assert_eq!(
        restored_journal
            .background_coding_root(&root.child_session_id)
            .unwrap()
            .spec,
        root
    );
    assert_eq!(
        restored_journal
            .background_coding_task(&task.task_id)
            .unwrap(),
        failed
    );
    assert_eq!(identity(&container), root.owner_container_identity);
    assert_eq!(identity(&root_path), root.root_identity);
    assert_eq!(
        fs::read(root_path.join("original.txt")).unwrap(),
        b"original root remains here"
    );
}

#[test]
fn backup_restores_submission_identity_and_its_only_captured_reference() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();
    let database = directory.path().join("main.db");
    let cas = sibling_cas(&database);
    let session = SessionId::new("n18-pending-input").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    journal.bind_workspace_root(workspace.binding()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal.bind_cas_root(&cas).unwrap();
    journal
        .save_input_draft("independent ordinary draft".to_owned(), Vec::new())
        .unwrap();
    let composer = journal.input_draft().unwrap().unwrap();
    let path = InputAttachmentPath::new("captured.txt").unwrap();
    let original = RecoveredInput {
        recovery_id: "n18-pending-queue".to_owned(),
        version: 0,
        input: "queued input awaiting confirmation".to_owned(),
        attachments: vec![InputAttachmentSelection::whole_file(path.clone())],
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Enqueue {
            queue_id: "n18-pending-queue".to_owned(),
        },
        reason: None,
    };
    let mut submission = InputSubmission {
        attempt: original.attempt.clone(),
        source: None,
        state: RecoveredInputState::Pending,
        reason: None,
        captured_attachments: Vec::new(),
    };
    assert_eq!(
        journal.reserve_input(&original, &submission).unwrap(),
        InputConsumption::Pending {
            recovery_id: original.recovery_id.clone(),
            version: original.version,
        }
    );
    let bytes = b"captured only by the unconfirmed submission";
    let blob =
        MutationBlobInput::new(bytes.to_vec(), "text/plain", CasSensitivity::Workspace).unwrap();
    let reference = journal.publish_input_attachment(&cas, &blob).unwrap();
    submission.state = RecoveredInputState::Unknown;
    submission.reason = Some("Queue commit acknowledgement was lost.".to_owned());
    submission.captured_attachments = vec![InputAttachment::new(path, reference.clone()).unwrap()];
    journal
        .update_input_submission(&original.recovery_id, original.version, &submission)
        .unwrap();
    // An unrelated editor snapshot must preserve the durable submission.
    journal.save_input_snapshot(&composer, &[]).unwrap();
    let effective = journal.recovered_inputs().unwrap();
    assert_eq!(effective.len(), 1);
    assert_eq!(effective[0].version, original.version);
    assert_eq!(effective[0].state, RecoveredInputState::Unknown);
    assert_eq!(
        effective[0].captured_attachments,
        submission.captured_attachments
    );
    drop(journal);

    let config = directory.path().join("config.json");
    write_config(&config, &database, &workspace_root, &session);
    let blob_path = cas.join("objects").join(reference.digest().to_lower_hex());
    let removed_blob = directory.path().join("removed-capture");
    fs::rename(&blob_path, &removed_blob).unwrap();
    let missing_backup = directory.path().join("missing-capture-backup");
    assert!(matches!(
        backup_data(&config, &missing_backup),
        Err(DataBackupError::Storage(SqliteJournalError::Cas { .. }))
    ));
    assert!(!missing_backup.exists());
    fs::rename(&removed_blob, &blob_path).unwrap();

    let backup = directory.path().join("backup");
    assert_eq!(backup_data(&config, &backup).unwrap().blobs, 1);
    let restored = directory.path().join("restored");
    assert_eq!(restore_data(&backup, &restored).unwrap().blobs, 1);
    let restored_database = restored.join("data/main.db");
    let journal = SqliteRuntimeJournal::open(&restored_database, session).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
    assert_eq!(journal.recovered_inputs().unwrap(), effective);
    assert_eq!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap(),
        Some(submission)
    );
    assert_eq!(
        journal
            .read_cas_blob(sibling_cas(&restored_database), &reference)
            .unwrap(),
        bytes
    );
}

#[test]
fn backup_restores_recovery_edits_and_material_referenced_only_by_the_edit() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();
    let database = directory.path().join("main.db");
    let cas = sibling_cas(&database);
    let session = SessionId::new("n18-recovery-edit").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    journal.bind_workspace_root(workspace.binding()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal.bind_cas_root(&cas).unwrap();
    journal
        .save_input_draft("ordinary message A".to_owned(), Vec::new())
        .unwrap();

    let text = "source 编辑🙂 excerpt tail";
    let material = journal
        .create_input_material(&cas, "recovery-source", text)
        .unwrap();
    let selection = InputAttachmentSelection::material(
        InputAttachmentPath::material("recovery-source", 1).unwrap(),
        material.source_blob.clone(),
        text.find('编').unwrap()..text.find(" tail").unwrap(),
    )
    .unwrap();
    let original = RecoveredInput {
        recovery_id: "recovery-message".to_owned(),
        version: 1,
        input: "original recovery R".to_owned(),
        attachments: Vec::new(),
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::StartTurn {
            command_id: CommandId::new("recovery-message").unwrap(),
            turn_id: TurnId::new("recovery-turn").unwrap(),
        },
        reason: Some("The original input was not accepted.".to_owned()),
    };
    let edit = RecoveryEditSnapshot {
        recovery_id: original.recovery_id.clone(),
        base_version: original.version,
        edit_version: 1,
        input: "edited recovery R2".to_owned(),
        attachments: vec![selection],
    };
    journal.save_recovery_edit(&original, &edit).unwrap();
    assert!(journal.delete_input_material("recovery-source").unwrap());
    assert!(journal.input_materials().unwrap().is_empty());
    drop(journal);

    let config = directory.path().join("config.json");
    write_config(&config, &database, &workspace_root, &session);
    let blob_path = cas
        .join("objects")
        .join(material.source_blob.digest().to_lower_hex());
    let removed_blob = directory.path().join("removed-source");
    fs::rename(&blob_path, &removed_blob).unwrap();
    let missing_backup = directory.path().join("missing-blob-backup");
    assert!(matches!(
        backup_data(&config, &missing_backup),
        Err(DataBackupError::Storage(SqliteJournalError::Cas { .. }))
    ));
    assert!(!missing_backup.exists());
    fs::rename(&removed_blob, &blob_path).unwrap();

    let backup = directory.path().join("backup");
    assert_eq!(backup_data(&config, &backup).unwrap().blobs, 1);
    let restored = directory.path().join("restored");
    assert_eq!(restore_data(&backup, &restored).unwrap().blobs, 1);
    let restored_database = restored.join("data/main.db");
    let mut journal = SqliteRuntimeJournal::open(&restored_database, session).unwrap();
    assert_eq!(
        journal.input_draft().unwrap().unwrap().input,
        "ordinary message A"
    );
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original.clone()]);
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    assert!(journal.input_materials().unwrap().is_empty());
    assert_eq!(
        journal
            .read_cas_blob(sibling_cas(&restored_database), &material.source_blob)
            .unwrap(),
        text.as_bytes()
    );
    journal
        .cancel_recovery_edit(&original.recovery_id, original.version)
        .unwrap();
    assert!(journal.recovery_edit().unwrap().is_none());
    assert_eq!(journal.recovered_inputs().unwrap(), vec![original]);
}

#[test]
fn backup_and_restore_reject_both_writable_roots_and_symlink_aliases() {
    const TEST_CHILD: &str = "CODEPURSUIT_N18_LINKED_BACKUP_TEST_CHILD";
    const TEST_KEY: &str = "CODEPURSUIT_N18_UNUSED_CREDENTIAL";
    if std::env::var(TEST_CHILD).as_deref() != Ok("1") {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "backup_and_restore_reject_both_writable_roots_and_symlink_aliases",
                "--exact",
                "--nocapture",
            ])
            .env(TEST_CHILD, "1")
            .env(TEST_KEY, "synthetic-n18-linked-backup-test-key")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
        return;
    }

    let directory = TestDirectory::new();
    let primary_root = directory.path().join("primary");
    let linked_root = directory.path().join("linked");
    fs::create_dir(&primary_root).unwrap();
    fs::create_dir(&linked_root).unwrap();
    let primary_alias = directory.path().join("primary-alias");
    let linked_alias = directory.path().join("linked-alias");
    symlink(&primary_root, &primary_alias).unwrap();
    symlink(&linked_root, &linked_alias).unwrap();

    let session = SessionId::new("n18-linked-backup-session").unwrap();
    let database = directory.path().join("linked.db");
    let config = directory.path().join("config.json");
    write_config(&config, &database, &primary_root, &session);
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    document["workspace_id"] = json!("n18-linked-backup-primary");
    document["linked_workspace"] = json!({
        "workspace_id": "n18-linked-backup-linked",
        "root": linked_root,
    });
    let config_text = serde_json::to_string_pretty(&document).unwrap();
    fs::write(&config, &config_text).unwrap();

    let product = Product::open_or_create(
        ProductConfig::from_json(&config_text).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    drop(product);

    let outside_backup = directory.path().join("backup-outside-roots");
    backup_data(&config, &outside_backup).unwrap();

    for (label, destination) in [
        ("primary root", primary_root.join("backup")),
        ("primary symlink alias", primary_alias.join("backup")),
        ("linked root", linked_root.join("backup")),
        ("linked symlink alias", linked_alias.join("backup")),
    ] {
        let result = backup_data(&config, &destination);
        assert!(
            matches!(result, Err(DataBackupError::DestinationInsideWorkspace(_))),
            "backup under {label} must be rejected, got {result:?}"
        );
        assert!(
            !destination.exists(),
            "backup under {label} must be rejected before creating its destination"
        );
    }

    for (label, destination) in [
        ("primary root", primary_root.join("restore")),
        ("primary symlink alias", primary_alias.join("restore")),
        ("linked root", linked_root.join("restore")),
        ("linked symlink alias", linked_alias.join("restore")),
    ] {
        let result = restore_data(&outside_backup, &destination);
        assert!(
            matches!(result, Err(DataBackupError::DestinationInsideWorkspace(_))),
            "restore under {label} must be rejected, got {result:?}"
        );
        assert!(
            !destination.exists(),
            "restore under {label} must be rejected before creating its destination"
        );
    }

    let backup_config: serde_json::Value =
        serde_json::from_slice(&fs::read(outside_backup.join("source-config.json")).unwrap())
            .unwrap();
    assert_eq!(backup_config["workspace_root"], json!(primary_root));
    assert_eq!(
        backup_config["linked_workspace"]["root"],
        json!(linked_root)
    );

    let restored = directory.path().join("restore-outside-roots");
    restore_data(&outside_backup, &restored).unwrap();
    let restored_config_path = restored.join("config.json");
    let restored_config_text = fs::read_to_string(&restored_config_path).unwrap();
    let restored_document: serde_json::Value = serde_json::from_str(&restored_config_text).unwrap();
    assert_eq!(restored_document["workspace_root"], json!(primary_root));
    assert_eq!(
        restored_document["linked_workspace"]["root"],
        json!(linked_root)
    );
    let reopened = Product::open_existing(
        ProductConfig::from_json(&restored_config_text).unwrap(),
        session,
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    drop(reopened);
}

#[path = "support/scripted_tools.rs"]
#[expect(
    dead_code,
    reason = "Backup fixtures use the provider but inspect restored files directly"
)]
mod scripted_tools;

#[path = "n18_backup_contract/grants.rs"]
mod grants;

#[test]
fn backup_and_restore_keep_parent_child_journals_drafts_and_captured_cas() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();

    let database = directory.path().join("main.db");
    let main_session = SessionId::new("n18-main-session").unwrap();
    seed_database(
        &database,
        main_session.clone(),
        &workspace,
        b"main captured payload",
        true,
    );
    let arbitrary_cas_wal = sibling_cas(&database).join("objects/unrelated-wal");
    fs::write(&arbitrary_cas_wal, b"this is a retained CAS file").unwrap();

    let mut parent = SqliteRuntimeJournal::open(&database, main_session.clone()).unwrap();
    let (invocations, research_descriptor) = grants::research_tasks(&parent, &workspace);
    let research_id = SessionId::new(invocations[0].child_session_id.clone()).unwrap();
    let research_digest = research_id.as_str().strip_prefix("research-").unwrap();
    let research_database = database
        .with_added_extension("research-data")
        .join(format!("{research_digest}.db"));
    fs::create_dir_all(research_database.parent().unwrap()).unwrap();
    seed_database_with_descriptor(
        &research_database,
        research_id.clone(),
        &workspace,
        &research_descriptor,
        b"research captured payload",
        false,
    );

    // Two executions share one research history, but retain separate terminal facts.
    let research_tasks = (1..=2)
        .zip(invocations)
        .map(|(invocation, task)| {
            parent.prepare_background_research_task(&task).unwrap();
            let terminal = json!({
                "state": "completed", "outcome": "Applied",
                "summary": format!("module {invocation} result"),
                "model_requests": invocation, "tool_calls": invocation,
                "usage": []
            })
            .to_string();
            parent
                .record_background_research_task_terminal(
                    &task.task_id,
                    BackgroundResearchTaskState::Completed,
                    &terminal,
                )
                .unwrap()
        })
        .collect::<Vec<_>>();
    let (coding_task, coding_descriptor) = grants::seed_coding_child(&database, &mut parent);
    let coding_id = SessionId::new(coding_task.spec.child_session_id.clone()).unwrap();
    let coding_identity = coding_id.as_str().strip_prefix("coding-").unwrap();
    drop(parent);

    let config = directory.path().join("config.json");
    write_config(&config, &database, &workspace_root, &main_session);

    let non_utf8_output = directory
        .path()
        .join(OsString::from_vec(b"non-utf8-\xff".to_vec()));
    let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["backup", "--config"])
        .arg(&config)
        .arg("--output")
        .arg(&non_utf8_output)
        .arg("--json")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        !non_utf8_output.exists(),
        "an unrepresentable report path must fail before publication"
    );

    let inside_workspace = workspace_root.join("backup");
    assert!(matches!(
        backup_data(&config, &inside_workspace),
        Err(DataBackupError::DestinationInsideWorkspace(_))
    ));
    let workspace_alias = directory.path().join("workspace-alias");
    symlink(&workspace_root, &workspace_alias).unwrap();
    assert!(matches!(
        backup_data(&config, &workspace_alias.join("backup")),
        Err(DataBackupError::DestinationInsideWorkspace(_))
    ));
    let overlapping_backup = sibling_cas(&database).join("nested-backup");
    assert!(matches!(
        backup_data(&config, &overlapping_backup),
        Err(DataBackupError::SourceOutputOverlap { .. })
    ));

    let busy_output = directory.path().join("busy-backup");
    let busy_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(owner_lock_path(&research_database))
        .unwrap();
    busy_lock.try_lock().unwrap();
    let error = backup_data(&config, &busy_output).unwrap_err();
    assert!(matches!(error, DataBackupError::Owner(_)));
    assert!(error.to_string().contains("writer holding"));
    assert!(!busy_output.exists());
    drop(busy_lock);

    // The old layout can still hold newer history under the same child ID.
    let legacy = database.with_extension("research");
    fs::create_dir(&legacy).unwrap();
    let other = legacy.join(research_database.file_name().unwrap());
    seed_database_with_descriptor(
        &other,
        research_id.clone(),
        &workspace,
        &research_descriptor,
        b"later research payload",
        true,
    );
    let saved = fs::read(&other).unwrap();
    let ambiguous = directory.path().join("ambiguous-backup");
    let error = backup_data(&config, &ambiguous).unwrap_err().to_string();
    assert!(error.contains(research_id.as_str()), "{error}");
    assert!(error.contains("both"), "{error}");
    assert!(!ambiguous.exists());
    assert_eq!(fs::read(&other).unwrap(), saved);
    fs::rename(legacy, directory.path().join("kept-separately")).unwrap();

    let backup = directory.path().join("native-backup");
    let backup_report = backup_data(&config, &backup).unwrap();
    assert_eq!(backup_report.databases, 3);
    assert_eq!(backup_report.sessions, 3);
    assert_eq!(backup_report.blobs, 3);
    assert_eq!(backup_report.pending_mutations, 0);
    assert_eq!(backup_report.config_path, backup.join("source-config.json"));
    assert!(!backup.join("data/main.db.owner.lock").exists());
    assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(backup.join("source-config.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );

    let restored = directory.path().join("native-restore");
    let restore_report = restore_data(&backup, &restored).unwrap();
    assert_eq!(restore_report.databases, 3);
    assert_eq!(restore_report.sessions, 3);
    assert_eq!(restore_report.blobs, 3);
    assert_eq!(restore_report.config_path, restored.join("config.json"));
    assert_eq!(fs::metadata(&restored).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(restored.join("data/main.db")).unwrap().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read(restored.join("data/main.db.cas/objects/unrelated-wal")).unwrap(),
        b"this is a retained CAS file"
    );
    let restored_config: serde_json::Value =
        serde_json::from_slice(&fs::read(&restore_report.config_path).unwrap()).unwrap();
    assert_eq!(
        restored_config["database_path"],
        restored.join("data/main.db").to_string_lossy().as_ref()
    );

    let restored_main = restored.join("data/main.db");
    let restored_main_cas = sibling_cas(&restored_main);
    let main = SqliteRuntimeJournal::open(&restored_main, main_session).unwrap();
    assert_eq!(
        main.list_background_research_tasks().unwrap(),
        research_tasks
    );
    assert_eq!(
        main.background_coding_task(&coding_task.spec.task_id)
            .unwrap(),
        coding_task
    );

    assert_eq!(
        main.input_draft().unwrap().unwrap().input,
        "unsent draft remains local"
    );
    let queued = main.follow_up_queue().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        main.read_cas_blob(&restored_main_cas, queued[0].captured_attachments[0].blob())
            .unwrap(),
        b"main captured payload"
    );

    for (database, session_id, descriptor, expected) in [
        (
            restored_main
                .with_added_extension("research-data")
                .join(format!("{research_digest}.db")),
            research_id,
            research_descriptor,
            b"research captured payload".as_slice(),
        ),
        (
            restored_main
                .with_added_extension("coding-data")
                .join(format!("{coding_identity}.db")),
            coding_id,
            coding_descriptor,
            b"coding captured payload".as_slice(),
        ),
    ] {
        let cas = sibling_cas(&database);
        let child = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        assert_eq!(child.session_descriptor(), Some(&descriptor));
        let queued = child.follow_up_queue().unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(
            child
                .read_cas_blob(&cas, queued[0].captured_attachments[0].blob())
                .unwrap(),
            expected
        );
    }

    assert!(matches!(
        restore_data(&backup, &restored),
        Err(DataBackupError::DestinationExists(path)) if path == restored
    ));
    assert!(matches!(
        restore_data(&backup, &backup.join("nested-restore")),
        Err(DataBackupError::SourceOutputOverlap { .. })
    ));
    let dangling_target = directory.path().join("dangling-target");
    symlink(directory.path().join("missing-target"), &dangling_target).unwrap();
    assert!(matches!(
        restore_data(&backup, &dangling_target),
        Err(DataBackupError::DestinationExists(path)) if path == dangling_target
    ));

    fs::write(backup.join("data/main.db"), b"corrupt database image").unwrap();
    let corrupt_restore = directory.path().join("corrupt-restore");
    assert!(restore_data(&backup, &corrupt_restore).is_err());
    assert!(!corrupt_restore.exists());

    assert!(matches!(
        backup_data(&config, &backup),
        Err(DataBackupError::DestinationExists(path)) if path == backup
    ));
}

#[path = "n18_backup_contract/extract.rs"]
mod extract;
#[path = "n18_backup_contract/failures.rs"]
mod failures;
#[path = "n18_backup_contract/ownership.rs"]
mod ownership;
#[path = "n18_backup_contract/rebind.rs"]
mod rebind;
