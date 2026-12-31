use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, ExpectedWorkspaceBaseV1, IntentDigest,
    ManagedMutationOperation, ManagedMutationRecordV1, Sha256Digest, ToolIntentBindingV1,
    WorkspaceRelativePathV1,
};
use codepursuit_platform::{
    ManagedWorkspace, WorkspaceApplyOutcome, WorkspaceFinalizeOutcome, WorkspaceFsError,
    WorkspaceWriteStage,
};
use codepursuit_protocol::{
    EffectId, ModelAttemptId, SessionId, ToolCallId, TurnId, WorkspaceId, WorkspaceMutationId,
};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const OLD: &[u8] = b"old workspace bytes\n";
const NEW: &[u8] = b"new workspace bytes\n";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-managed-write-security-{label}-{}-{}",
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

fn id<T>(
    value: &str,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value.to_owned()).unwrap()
}

fn blob(bytes: &[u8]) -> CasBlobReferenceV1 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut fixed = [0_u8; 32];
    fixed.copy_from_slice(&digest);
    CasBlobReferenceV1::new(
        Sha256Digest::from_bytes(fixed),
        u64::try_from(bytes.len()).unwrap(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap()
}

fn binding(effect: &str) -> ToolIntentBindingV1 {
    ToolIntentBindingV1::new(
        id("session", SessionId::new),
        id("turn", TurnId::new),
        id("attempt", ModelAttemptId::new),
        id("tool-call", ToolCallId::new),
        IntentDigest::new("sha256:managed-write-security-fixture").unwrap(),
        id(effect, EffectId::new),
    )
}

fn record(
    workspace: &ManagedWorkspace,
    mutation: &str,
    operation: ManagedMutationOperation,
    target: &str,
) -> ManagedMutationRecordV1 {
    let relative = WorkspaceRelativePathV1::new(target).unwrap();
    let expected = workspace.inspect_expected_base(&relative).unwrap();
    let (expected, proposed, backup) = match operation {
        ManagedMutationOperation::Create => {
            assert_eq!(expected, ExpectedWorkspaceBaseV1::Absent);
            (expected, Some(blob(NEW)), None)
        }
        ManagedMutationOperation::Replace => {
            let backup = match &expected {
                ExpectedWorkspaceBaseV1::Existing { content, .. } => content.clone(),
                ExpectedWorkspaceBaseV1::Absent => panic!("replace fixture must exist"),
            };
            (expected, Some(blob(NEW)), Some(backup))
        }
        ManagedMutationOperation::Delete => {
            let backup = match &expected {
                ExpectedWorkspaceBaseV1::Existing { content, .. } => content.clone(),
                ExpectedWorkspaceBaseV1::Absent => panic!("delete fixture must exist"),
            };
            (expected, None, Some(backup))
        }
        ManagedMutationOperation::Move => panic!("use move_record for Move fixtures"),
    };
    ManagedMutationRecordV1::new(
        id(mutation, WorkspaceMutationId::new),
        workspace.binding().workspace_id().clone(),
        relative,
        operation,
        expected,
        proposed,
        backup,
        binding(&format!("effect-{mutation}")),
    )
    .unwrap()
}

fn move_record(
    workspace: &ManagedWorkspace,
    mutation: &str,
    source: &str,
    destination: &str,
) -> ManagedMutationRecordV1 {
    let source = WorkspaceRelativePathV1::new(source).unwrap();
    let destination = WorkspaceRelativePathV1::new(destination).unwrap();
    let (expected, _) = workspace.snapshot_mutation_base(&source).unwrap();
    let backup = match &expected {
        ExpectedWorkspaceBaseV1::Existing { content, .. } => content.clone(),
        ExpectedWorkspaceBaseV1::Absent => panic!("move source fixture must exist"),
    };
    ManagedMutationRecordV1::new_move(
        id(mutation, WorkspaceMutationId::new),
        workspace.binding().workspace_id().clone(),
        source,
        destination,
        expected,
        backup,
        binding(&format!("effect-{mutation}")),
    )
    .unwrap()
}

#[test]
fn create_replace_delete_are_handle_relative_atomic_and_exactly_finalized() {
    for operation in [
        ManagedMutationOperation::Create,
        ManagedMutationOperation::Replace,
        ManagedMutationOperation::Delete,
    ] {
        let directory = TestDirectory::new(operation.as_str());
        fs::create_dir(directory.path().join("nested")).unwrap();
        fs::set_permissions(
            directory.path().join("nested"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let target = directory.path().join("nested/target.txt");
        if operation != ManagedMutationOperation::Create {
            fs::write(&target, OLD).unwrap();
        }
        let workspace =
            ManagedWorkspace::open(directory.path(), id("workspace", WorkspaceId::new)).unwrap();
        let record = record(
            &workspace,
            operation.as_str(),
            operation,
            "nested/target.txt",
        );
        let mut stages = Vec::new();
        let outcome = workspace
            .apply_or_reconcile(&record, record.proposed().map(|_| NEW), &mut |stage| {
                stages.push(stage)
            })
            .unwrap();
        assert_eq!(outcome, WorkspaceApplyOutcome::DurablyApplied);
        assert!(stages.contains(&WorkspaceWriteStage::ExpectedBaseValidated));
        assert!(stages.contains(&WorkspaceWriteStage::TargetAtomicallyPublished));
        assert!(stages.contains(&WorkspaceWriteStage::TargetDirectorySynced));
        match operation {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => {
                assert_eq!(fs::read(&target).unwrap(), NEW);
                if operation == ManagedMutationOperation::Create {
                    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o600);
                }
            }
            ManagedMutationOperation::Delete => assert!(!target.exists()),
            ManagedMutationOperation::Move => unreachable!("Move has its own two-path test"),
        }

        let finalized = workspace
            .finalize_or_reconcile(&record, &mut |_| {})
            .unwrap();
        assert_eq!(finalized, WorkspaceFinalizeOutcome::Finalized);
        assert!(matches!(
            workspace
                .finalize_or_reconcile(&record, &mut |_| {})
                .unwrap(),
            WorkspaceFinalizeOutcome::Finalized | WorkspaceFinalizeOutcome::AlreadyFinalized
        ));
    }
}

#[test]
fn move_uses_one_cross_parent_rename_and_preserves_inode_bytes_and_mode() {
    let directory = TestDirectory::new("move-cross-parent");
    let source_parent = directory.path().join("source");
    fs::create_dir(&source_parent).unwrap();
    fs::set_permissions(&source_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let source = source_parent.join("script");
    fs::write(&source, OLD).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o751)).unwrap();
    let before = fs::metadata(&source).unwrap();

    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-cross-parent", WorkspaceId::new),
    )
    .unwrap();
    let record = move_record(
        &workspace,
        "mutation-move-cross-parent",
        "source/script",
        "new/nested/script",
    );
    let mut stages = Vec::new();
    assert_eq!(
        workspace
            .apply_or_reconcile(&record, None, &mut |stage| stages.push(stage))
            .unwrap(),
        WorkspaceApplyOutcome::DurablyApplied
    );

    let destination = directory.path().join("new/nested/script");
    let after = fs::metadata(&destination).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&destination).unwrap(), OLD);
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(after.mode() & 0o7777, before.mode() & 0o7777);
    assert_eq!(
        fs::metadata(destination.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    let file_sync = stages
        .iter()
        .position(|stage| *stage == WorkspaceWriteStage::MoveFileSynced)
        .unwrap();
    let rename = stages
        .iter()
        .position(|stage| *stage == WorkspaceWriteStage::TargetAtomicallyPublished)
        .unwrap();
    assert!(file_sync < rename, "file data must be synced before rename");
    assert!(stages.contains(&WorkspaceWriteStage::TargetAtomicallyPublished));
    assert!(stages.contains(&WorkspaceWriteStage::TargetDirectorySynced));
    assert_eq!(
        workspace
            .finalize_or_reconcile(&record, &mut |_| {})
            .unwrap(),
        WorkspaceFinalizeOutcome::Finalized
    );
}

#[test]
fn move_retries_from_the_source_after_a_crash_at_the_file_sync_boundary() {
    let directory = TestDirectory::new("move-file-sync-recovery");
    fs::create_dir(directory.path().join("source")).unwrap();
    fs::create_dir(directory.path().join("destination")).unwrap();
    fs::set_permissions(
        directory.path().join("source"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(
        directory.path().join("destination"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let source = directory.path().join("source/file");
    let destination = directory.path().join("destination/file");
    fs::write(&source, OLD).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-file-sync", WorkspaceId::new),
    )
    .unwrap();
    let record = move_record(
        &workspace,
        "mutation-move-file-sync",
        "source/file",
        "destination/file",
    );
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = workspace.apply_or_reconcile(&record, None, &mut |stage| {
            if stage == WorkspaceWriteStage::MoveFileSynced {
                panic!("simulated process loss after file fsync and before rename");
            }
        });
    }));
    assert!(crashed.is_err());
    assert_eq!(fs::read(&source).unwrap(), OLD);
    assert!(!destination.exists());

    let reopened = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-file-sync", WorkspaceId::new),
    )
    .unwrap();
    assert_eq!(
        reopened
            .apply_or_reconcile(&record, None, &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::DurablyApplied
    );
    assert!(!source.exists());
    assert_eq!(fs::read(&destination).unwrap(), OLD);
}

#[test]
fn move_rejects_stale_source_and_occupied_destination_without_touching_either() {
    let stale_directory = TestDirectory::new("move-stale-source");
    fs::create_dir(stale_directory.path().join("dest")).unwrap();
    fs::set_permissions(
        stale_directory.path().join("dest"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let source = stale_directory.path().join("source");
    fs::write(&source, OLD).unwrap();
    let stale_workspace = ManagedWorkspace::open(
        stale_directory.path(),
        id("workspace-move-stale", WorkspaceId::new),
    )
    .unwrap();
    let stale_record = move_record(
        &stale_workspace,
        "mutation-move-stale",
        "source",
        "dest/target",
    );
    fs::write(&source, b"external stale source\n").unwrap();
    assert_eq!(
        stale_workspace
            .apply_or_reconcile(&stale_record, None, &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::Conflict
    );
    assert_eq!(fs::read(&source).unwrap(), b"external stale source\n");
    assert!(!stale_directory.path().join("dest/target").exists());

    let occupied_directory = TestDirectory::new("move-occupied-destination");
    fs::create_dir(occupied_directory.path().join("dest")).unwrap();
    fs::set_permissions(
        occupied_directory.path().join("dest"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let occupied_source = occupied_directory.path().join("source");
    let occupied_destination = occupied_directory.path().join("dest/target");
    fs::write(&occupied_source, OLD).unwrap();
    fs::write(&occupied_destination, b"leave destination alone\n").unwrap();
    let occupied_workspace = ManagedWorkspace::open(
        occupied_directory.path(),
        id("workspace-move-occupied", WorkspaceId::new),
    )
    .unwrap();
    let occupied_record = move_record(
        &occupied_workspace,
        "mutation-move-occupied",
        "source",
        "dest/target",
    );
    assert_eq!(
        occupied_workspace
            .apply_or_reconcile(&occupied_record, None, &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::Conflict
    );
    assert_eq!(fs::read(&occupied_source).unwrap(), OLD);
    assert_eq!(
        fs::read(&occupied_destination).unwrap(),
        b"leave destination alone\n"
    );
}

#[test]
fn move_reconciles_a_post_rename_crash_by_syncing_both_parent_directories() {
    let directory = TestDirectory::new("move-post-rename-recovery");
    let source_parent = directory.path().join("source");
    let destination_parent = directory.path().join("destination");
    fs::create_dir(&source_parent).unwrap();
    fs::create_dir(&destination_parent).unwrap();
    fs::set_permissions(&source_parent, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&destination_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let source = source_parent.join("file");
    fs::write(&source, OLD).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    let before = fs::metadata(&source).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-recovery", WorkspaceId::new),
    )
    .unwrap();
    let record = move_record(
        &workspace,
        "mutation-move-recovery",
        "source/file",
        "destination/file",
    );
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = workspace.apply_or_reconcile(&record, None, &mut |stage| {
            if stage == WorkspaceWriteStage::TargetAtomicallyPublished {
                panic!("simulated process loss after rename and before directory sync");
            }
        });
    }));
    assert!(crashed.is_err());
    assert!(!source.exists());
    assert_eq!(fs::read(destination_parent.join("file")).unwrap(), OLD);

    let reopened = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-recovery", WorkspaceId::new),
    )
    .unwrap();
    let mut recovery_stages = Vec::new();
    assert_eq!(
        reopened
            .apply_or_reconcile(&record, None, &mut |stage| recovery_stages.push(stage))
            .unwrap(),
        WorkspaceApplyOutcome::DurablyApplied
    );
    assert!(recovery_stages.contains(&WorkspaceWriteStage::MoveFileSynced));
    let after = fs::metadata(destination_parent.join("file")).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(after.mode() & 0o7777, before.mode() & 0o7777);
    assert_eq!(
        reopened
            .finalize_or_reconcile(&record, &mut |_| {})
            .unwrap(),
        WorkspaceFinalizeOutcome::Finalized
    );
}

#[test]
fn move_recovery_preserves_unexpected_entries_at_both_endpoints() {
    let directory = TestDirectory::new("move-ambiguous-recovery");
    let source_parent = directory.path().join("source");
    let destination_parent = directory.path().join("destination");
    fs::create_dir(&source_parent).unwrap();
    fs::create_dir(&destination_parent).unwrap();
    fs::set_permissions(&source_parent, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&destination_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let source = source_parent.join("file");
    let destination = destination_parent.join("file");
    fs::write(&source, OLD).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-ambiguous", WorkspaceId::new),
    )
    .unwrap();
    let record = move_record(
        &workspace,
        "mutation-move-ambiguous",
        "source/file",
        "destination/file",
    );
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = workspace.apply_or_reconcile(&record, None, &mut |stage| {
            if stage == WorkspaceWriteStage::TargetAtomicallyPublished {
                panic!("simulated process loss after rename and before directory sync");
            }
        });
    }));
    assert!(crashed.is_err());
    fs::write(&source, b"external source occupant\n").unwrap();

    let reopened = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-ambiguous", WorkspaceId::new),
    )
    .unwrap();
    assert_eq!(
        reopened
            .apply_or_reconcile(&record, None, &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::Conflict
    );
    assert_eq!(fs::read(&source).unwrap(), b"external source occupant\n");
    assert_eq!(fs::read(&destination).unwrap(), OLD);
}

#[test]
fn move_parent_swap_before_rename_preserves_the_source_and_replacement_namespace() {
    let directory = TestDirectory::new("move-parent-swap");
    let source_parent = directory.path().join("source");
    let destination_parent = directory.path().join("destination");
    let parked_destination = directory.path().join("parked-destination");
    fs::create_dir(&source_parent).unwrap();
    fs::create_dir(&destination_parent).unwrap();
    fs::set_permissions(&source_parent, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&destination_parent, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(source_parent.join("file"), OLD).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-parent-swap", WorkspaceId::new),
    )
    .unwrap();
    let record = move_record(
        &workspace,
        "mutation-move-parent-swap",
        "source/file",
        "destination/file",
    );
    let mut swapped = false;
    let outcome = workspace.apply_or_reconcile(&record, None, &mut |stage| {
        if stage == WorkspaceWriteStage::BeforeTargetPublish && !swapped {
            fs::rename(&destination_parent, &parked_destination).unwrap();
            fs::create_dir(&destination_parent).unwrap();
            fs::set_permissions(&destination_parent, fs::Permissions::from_mode(0o700)).unwrap();
            swapped = true;
        }
    });
    assert!(swapped);
    assert!(matches!(
        outcome,
        Err(WorkspaceFsError::ParentNamespaceChanged)
    ));
    assert_eq!(fs::read(source_parent.join("file")).unwrap(), OLD);
    assert!(!parked_destination.join("file").exists());
    assert!(!destination_parent.join("file").exists());
}

#[test]
fn inverse_move_refuses_to_replace_an_occupied_original_path() {
    let directory = TestDirectory::new("move-inverse-conflict");
    fs::create_dir(directory.path().join("right")).unwrap();
    fs::set_permissions(
        directory.path().join("right"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let original = directory.path().join("left/file");
    let moved = directory.path().join("right/file");
    fs::create_dir(directory.path().join("left")).unwrap();
    fs::set_permissions(
        directory.path().join("left"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(&original, OLD).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-move-inverse-conflict", WorkspaceId::new),
    )
    .unwrap();
    let forward = move_record(
        &workspace,
        "mutation-move-forward",
        "left/file",
        "right/file",
    );
    assert_eq!(
        workspace
            .apply_or_reconcile(&forward, None, &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::DurablyApplied
    );
    let inverse = move_record(
        &workspace,
        "mutation-move-inverse",
        "right/file",
        "left/file",
    );
    fs::write(&original, b"external occupant\n").unwrap();
    assert_eq!(
        workspace
            .apply_or_reconcile(&inverse, None, &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::Conflict
    );
    assert_eq!(fs::read(&moved).unwrap(), OLD);
    assert_eq!(fs::read(&original).unwrap(), b"external occupant\n");
}

#[test]
fn replace_preserves_ordinary_permissions_and_drops_special_bits() {
    let directory = TestDirectory::new("replace-permissions");
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-replace-permissions", WorkspaceId::new),
    )
    .unwrap();

    for (mutation, initial_mode, expected_mode) in [
        ("mutation-readable", 0o640, 0o640),
        ("mutation-executable", 0o751, 0o751),
        ("mutation-read-only", 0o444, 0o444),
        ("mutation-special", 0o6751, 0o751),
    ] {
        let target = directory.path().join(mutation);
        fs::write(&target, OLD).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(initial_mode)).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().mode() & 0o7777,
            initial_mode,
            "fixture mode was not installed for {mutation}"
        );
        let record = record(
            &workspace,
            mutation,
            ManagedMutationOperation::Replace,
            mutation,
        );

        assert_eq!(
            workspace
                .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
                .unwrap(),
            WorkspaceApplyOutcome::DurablyApplied
        );
        assert_eq!(
            fs::metadata(&target).unwrap().mode() & 0o7777,
            expected_mode,
            "unexpected mode for {mutation}"
        );
    }
}

#[test]
fn replace_recovers_a_read_only_staging_file_with_its_original_mode() {
    for (case, crash_stage) in [
        (
            "content-written",
            WorkspaceWriteStage::StagingContentWritten,
        ),
        ("file-synced", WorkspaceWriteStage::StagingFileSynced),
    ] {
        let directory = TestDirectory::new(&format!("replace-read-only-recovery-{case}"));
        let target = directory.path().join("script");
        fs::write(&target, OLD).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
        let workspace = ManagedWorkspace::open(
            directory.path(),
            id("workspace-read-only-recovery", WorkspaceId::new),
        )
        .unwrap();
        let record = record(
            &workspace,
            &format!("mutation-read-only-recovery-{case}"),
            ManagedMutationOperation::Replace,
            "script",
        );

        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = workspace.apply_or_reconcile(&record, Some(NEW), &mut |stage| {
                if stage == crash_stage {
                    panic!("crash at {crash_stage:?}");
                }
            });
        }));
        assert!(crashed.is_err());

        assert_eq!(
            workspace
                .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
                .unwrap(),
            WorkspaceApplyOutcome::DurablyApplied
        );
        assert_eq!(fs::read(&target).unwrap(), NEW);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o444);
    }
}

#[test]
fn explicit_replace_permissions_survive_pre_and_post_publish_recovery() {
    for (case, crash_stage) in [
        ("before-publish", WorkspaceWriteStage::StagingContentWritten),
        (
            "after-publish",
            WorkspaceWriteStage::TargetAtomicallyPublished,
        ),
    ] {
        let directory = TestDirectory::new(&format!("explicit-permissions-{case}"));
        let target = directory.path().join("script");
        fs::write(&target, OLD).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
        let workspace = ManagedWorkspace::open(
            directory.path(),
            id("workspace-explicit-permissions", WorkspaceId::new),
        )
        .unwrap();
        let record = record(
            &workspace,
            &format!("mutation-explicit-permissions-{case}"),
            ManagedMutationOperation::Replace,
            "script",
        )
        .with_proposed_permissions(0o751)
        .unwrap();

        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = workspace.apply_or_reconcile(&record, Some(NEW), &mut |stage| {
                if stage == crash_stage {
                    panic!("crash at {crash_stage:?}");
                }
            });
        }));
        assert!(crashed.is_err());
        assert_eq!(
            workspace
                .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
                .unwrap(),
            WorkspaceApplyOutcome::DurablyApplied
        );
        assert_eq!(fs::read(&target).unwrap(), NEW);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o751);

        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            workspace
                .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
                .unwrap(),
            WorkspaceApplyOutcome::RecoveryRequired
        );
        assert_eq!(
            workspace
                .finalize_or_reconcile(&record, &mut |_| {})
                .unwrap(),
            WorkspaceFinalizeOutcome::RecoveryRequired
        );
    }
}

#[test]
fn staging_recovery_verifies_reopened_entry_before_changing_its_permissions() {
    let directory = TestDirectory::new("staging-recovery-verify-before-chmod");
    let target = directory.path().join("script");
    fs::write(&target, OLD).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-verify-before-chmod", WorkspaceId::new),
    )
    .unwrap();
    let record = record(
        &workspace,
        "mutation-verify-before-chmod",
        ManagedMutationOperation::Replace,
        "script",
    );

    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = workspace.apply_or_reconcile(&record, Some(NEW), &mut |stage| {
            if stage == WorkspaceWriteStage::StagingFileSynced {
                panic!("leave proposed bytes in the replacement stage");
            }
        });
    }));
    assert!(crashed.is_err());

    let auxiliary = directory
        .path()
        .join(workspace.auxiliary_entry_name(&record));
    let mut changed_auxiliary = false;
    let result = workspace.apply_or_reconcile(&record, Some(NEW), &mut |stage| {
        if stage == WorkspaceWriteStage::ExpectedBaseValidated && !changed_auxiliary {
            fs::remove_file(&auxiliary).unwrap();
            fs::write(&auxiliary, b"different staging bytes").unwrap();
            fs::set_permissions(&auxiliary, fs::Permissions::from_mode(0o600)).unwrap();
            changed_auxiliary = true;
        }
    });

    assert!(changed_auxiliary);
    assert!(matches!(
        result,
        Err(WorkspaceFsError::ProposedContentCorrupt)
    ));
    assert_eq!(fs::read(&target).unwrap(), OLD);
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o644);
    assert_eq!(
        fs::metadata(&auxiliary).unwrap().mode() & 0o7777,
        0o600,
        "rejected auxiliary entry had its permissions changed"
    );
}

#[test]
fn mutation_base_snapshot_returns_expected_base_and_the_inspected_bytes() {
    let directory = TestDirectory::new("mutation-base-snapshot");
    fs::write(directory.path().join("existing.txt"), OLD).unwrap();
    let workspace =
        ManagedWorkspace::open(directory.path(), id("workspace-snapshot", WorkspaceId::new))
            .unwrap();

    let existing = workspace
        .snapshot_mutation_base(&WorkspaceRelativePathV1::new("existing.txt").unwrap())
        .unwrap();
    assert!(matches!(
        existing.0,
        ExpectedWorkspaceBaseV1::Existing { .. }
    ));
    assert_eq!(existing.1.as_deref(), Some(OLD));

    let absent = workspace
        .snapshot_mutation_base(&WorkspaceRelativePathV1::new("absent.txt").unwrap())
        .unwrap();
    assert_eq!(absent, (ExpectedWorkspaceBaseV1::Absent, None));

    let nested_absent = workspace
        .snapshot_mutation_base(&WorkspaceRelativePathV1::new("missing/parent/file.txt").unwrap())
        .unwrap();
    assert_eq!(nested_absent, (ExpectedWorkspaceBaseV1::Absent, None));
    assert!(!directory.path().join("missing").exists());
}

#[test]
fn create_builds_missing_parent_directories_only_during_apply() {
    let directory = TestDirectory::new("nested-create");
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-nested-create", WorkspaceId::new),
    )
    .unwrap();
    let target = WorkspaceRelativePathV1::new("calculator/lib/errors.py").unwrap();
    assert_eq!(
        workspace.snapshot_mutation_base(&target).unwrap(),
        (ExpectedWorkspaceBaseV1::Absent, None)
    );
    assert!(!directory.path().join("calculator").exists());

    let record = record(
        &workspace,
        "mutation-nested-create",
        ManagedMutationOperation::Create,
        target.as_str(),
    );
    assert_eq!(
        workspace
            .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::DurablyApplied
    );
    assert_eq!(
        fs::read(directory.path().join("calculator/lib/errors.py")).unwrap(),
        NEW
    );
    assert_eq!(
        workspace
            .finalize_or_reconcile(&record, &mut |_| {})
            .unwrap(),
        WorkspaceFinalizeOutcome::Finalized
    );
}

#[test]
fn missing_parent_symlink_is_rejected_without_following_or_overwriting_it() {
    let directory = TestDirectory::new("nested-symlink");
    let outside = TestDirectory::new("nested-symlink-outside");
    fs::write(outside.path().join("canary"), b"outside-canary").unwrap();
    symlink(outside.path(), directory.path().join("calculator")).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-nested-symlink", WorkspaceId::new),
    )
    .unwrap();
    let target = WorkspaceRelativePathV1::new("calculator/errors.py").unwrap();
    assert!(matches!(
        workspace.snapshot_mutation_base(&target),
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
    let record = ManagedMutationRecordV1::new(
        id("mutation-nested-symlink", WorkspaceMutationId::new),
        workspace.binding().workspace_id().clone(),
        target,
        ManagedMutationOperation::Create,
        ExpectedWorkspaceBaseV1::Absent,
        Some(blob(NEW)),
        None,
        binding("effect-nested-symlink"),
    )
    .unwrap();
    assert!(matches!(
        workspace.apply_or_reconcile(&record, Some(NEW), &mut |_| {}),
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
    assert_eq!(
        fs::read(outside.path().join("canary")).unwrap(),
        b"outside-canary"
    );
    assert!(!outside.path().join("errors.py").exists());
}

#[test]
fn crash_after_missing_parents_are_synced_leaves_an_exactly_retryable_create() {
    let directory = TestDirectory::new("nested-create-crash");
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-nested-create-crash", WorkspaceId::new),
    )
    .unwrap();
    let record = record(
        &workspace,
        "mutation-nested-create-crash",
        ManagedMutationOperation::Create,
        "calculator/lib/errors.py",
    );
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut observer = |stage| {
            if stage == WorkspaceWriteStage::ParentDirectoryResolved {
                panic!("crash after missing parent directories are durable");
            }
        };
        let _ = workspace.apply_or_reconcile(&record, Some(NEW), &mut observer);
    }));
    assert!(crashed.is_err());
    assert!(directory.path().join("calculator/lib").is_dir());
    assert!(!directory.path().join("calculator/lib/errors.py").exists());

    assert_eq!(
        workspace
            .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
            .unwrap(),
        WorkspaceApplyOutcome::DurablyApplied
    );
}

#[test]
fn traversal_symlink_hardlink_special_and_git_targets_fail_closed() {
    for raw in [
        "/absolute",
        "../escape",
        "a/../b",
        "a//b",
        "a\\b",
        ".git/config",
    ] {
        if raw == ".git/config" {
            continue;
        }
        assert!(WorkspaceRelativePathV1::new(raw).is_err(), "{raw}");
    }

    let directory = TestDirectory::new("hostile");
    let outside = TestDirectory::new("outside");
    fs::write(outside.path().join("sentinel"), b"outside-canary").unwrap();
    symlink(outside.path(), directory.path().join("link")).unwrap();
    fs::write(directory.path().join("hard-source"), OLD).unwrap();
    fs::hard_link(
        directory.path().join("hard-source"),
        directory.path().join("hard-target"),
    )
    .unwrap();
    let fifo = directory.path().join("fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    fs::create_dir(directory.path().join(".git")).unwrap();
    fs::write(directory.path().join(".git/config"), OLD).unwrap();

    let workspace =
        ManagedWorkspace::open(directory.path(), id("workspace-hostile", WorkspaceId::new))
            .unwrap();
    for target in [
        "link/sentinel",
        "hard-target",
        "fifo",
        ".git/config",
        ".GIT/config",
        "nested/.Git/config",
    ] {
        let result =
            workspace.inspect_expected_base(&WorkspaceRelativePathV1::new(target).unwrap());
        assert!(
            matches!(
                result,
                Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
                    | Err(WorkspaceFsError::HardlinkTargetDisallowed)
                    | Err(WorkspaceFsError::UnsafeFileType)
                    | Err(WorkspaceFsError::GitMetadataDisallowed)
            ),
            "unexpected result for {target}: {result:?}"
        );
    }
    assert_eq!(
        fs::read(outside.path().join("sentinel")).unwrap(),
        b"outside-canary"
    );
}

#[test]
fn case_and_unicode_targets_keep_one_exact_filesystem_identity() {
    let directory = TestDirectory::new("case-unicode");
    fs::write(directory.path().join("case.txt"), b"lowercase-canary").unwrap();
    fs::write(
        directory.path().join("cafe\u{301}.txt"),
        b"decomposed-canary",
    )
    .unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-case-unicode", WorkspaceId::new),
    )
    .unwrap();

    for (mutation, target) in [
        ("mutation-case", "Case.txt"),
        ("mutation-unicode", "caf\u{e9}.txt"),
    ] {
        let record = record(
            &workspace,
            mutation,
            ManagedMutationOperation::Create,
            target,
        );
        assert_eq!(
            workspace
                .apply_or_reconcile(&record, Some(NEW), &mut |_| {})
                .unwrap(),
            WorkspaceApplyOutcome::DurablyApplied
        );
        assert_eq!(
            workspace
                .finalize_or_reconcile(&record, &mut |_| {})
                .unwrap(),
            WorkspaceFinalizeOutcome::Finalized
        );
        assert_eq!(fs::read(directory.path().join(target)).unwrap(), NEW);
    }
    assert_eq!(
        fs::read(directory.path().join("case.txt")).unwrap(),
        b"lowercase-canary"
    );
    assert_eq!(
        fs::read(directory.path().join("cafe\u{301}.txt")).unwrap(),
        b"decomposed-canary"
    );
}

#[test]
fn workspace_root_binding_survives_a_new_bind_mount() {
    const REBOUND_ROOT: &str = "CODEPURSUIT_TEST_REBOUND_WORKSPACE_ROOT";
    let mount_id = |root: &Path| {
        use rustix::fs::{AtFlags, StatxFlags, statx};
        let root = File::open(root).unwrap();
        let observed = statx(&root, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID).unwrap();
        assert_ne!(observed.stx_mask & StatxFlags::MNT_ID.bits(), 0);
        observed.stx_mnt_id.to_be_bytes()
    };
    let file_identity = |workspace: &ManagedWorkspace| match workspace
        .inspect_expected_base(&WorkspaceRelativePathV1::new("target").unwrap())
        .unwrap()
    {
        ExpectedWorkspaceBaseV1::Existing { identity, .. } => identity,
        ExpectedWorkspaceBaseV1::Absent => panic!("rebound target must exist"),
    };
    if let Some(root) = std::env::var_os(REBOUND_ROOT) {
        let root = PathBuf::from(root);
        let workspace =
            ManagedWorkspace::open(&root, id("workspace-rebound", WorkspaceId::new)).unwrap();
        fs::write(
            root.join("rebound-root-identity"),
            workspace.binding().root_identity().as_bytes(),
        )
        .unwrap();
        fs::write(root.join("rebound-mount-id"), mount_id(&root)).unwrap();
        fs::write(
            root.join("rebound-file-identity"),
            file_identity(&workspace).as_bytes(),
        )
        .unwrap();
        return;
    }

    let directory = TestDirectory::new("root-rebound");
    fs::write(directory.path().join("target"), OLD).unwrap();
    let workspace =
        ManagedWorkspace::open(directory.path(), id("workspace-rebound", WorkspaceId::new))
            .unwrap();
    let original_mount_id = mount_id(directory.path());
    let original_file_identity = file_identity(&workspace);
    let output = Command::new("bwrap")
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--bind",
        ])
        .arg(directory.path())
        .arg(directory.path())
        .args(["--proc", "/proc", "--clearenv", "--setenv", REBOUND_ROOT])
        .arg(directory.path())
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "workspace_root_binding_survives_a_new_bind_mount",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "rebound child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(
        fs::read(directory.path().join("rebound-mount-id")).unwrap(),
        original_mount_id,
        "the Workspace must be observed through a different mount"
    );
    assert_eq!(
        fs::read(directory.path().join("rebound-root-identity")).unwrap(),
        workspace.binding().root_identity().as_bytes(),
        "the same directory must retain its durable Workspace binding"
    );
    assert_ne!(
        fs::read(directory.path().join("rebound-file-identity")).unwrap(),
        original_file_identity.as_bytes(),
        "file expected bases must still bind their observed mount"
    );
}

#[test]
fn stale_base_and_root_namespace_swap_never_overwrite_external_content() {
    let holder = TestDirectory::new("root-swap-holder");
    let root = holder.path().join("workspace");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("target"), OLD).unwrap();
    let workspace = ManagedWorkspace::open(&root, id("workspace-swap", WorkspaceId::new)).unwrap();
    let record = record(
        &workspace,
        "mutation-swap",
        ManagedMutationOperation::Replace,
        "target",
    );

    fs::write(root.join("target"), b"external-change").unwrap();
    let result = workspace.apply_or_reconcile(&record, Some(NEW), &mut |_| {});
    assert!(matches!(result, Ok(WorkspaceApplyOutcome::Conflict)));
    assert_eq!(fs::read(root.join("target")).unwrap(), b"external-change");

    let parked = holder.path().join("parked");
    fs::rename(&root, &parked).unwrap();
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("target"), b"decoy").unwrap();
    let result = workspace.apply_or_reconcile(&record, Some(NEW), &mut |_| {});
    assert!(matches!(
        result,
        Err(WorkspaceFsError::WorkspaceRootChanged)
    ));
    assert_eq!(fs::read(root.join("target")).unwrap(), b"decoy");
    assert_eq!(fs::read(parked.join("target")).unwrap(), b"external-change");
}

#[test]
fn parent_namespace_swap_at_publication_barriers_never_touches_the_replacement_path() {
    for swap_stage in [
        WorkspaceWriteStage::BeforeTargetPublish,
        WorkspaceWriteStage::TargetAtomicallyPublished,
        WorkspaceWriteStage::TargetDirectorySynced,
    ] {
        let holder = TestDirectory::new("parent-swap");
        let parent = holder.path().join("nested");
        let parked = holder.path().join("parked");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(parent.join("target"), OLD).unwrap();
        let workspace =
            ManagedWorkspace::open(holder.path(), id("workspace-parent-swap", WorkspaceId::new))
                .unwrap();
        let record = record(
            &workspace,
            "mutation-parent-swap",
            ManagedMutationOperation::Replace,
            "nested/target",
        );
        let mut swapped = false;
        let result = workspace.apply_or_reconcile(&record, Some(NEW), &mut |stage| {
            if stage == swap_stage && !swapped {
                fs::rename(&parent, &parked).unwrap();
                fs::create_dir(&parent).unwrap();
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
                fs::write(parent.join("target"), b"replacement-path-canary").unwrap();
                swapped = true;
            }
        });
        assert!(swapped, "stage was not observed: {swap_stage:?}");
        assert!(matches!(
            result,
            Err(WorkspaceFsError::ParentNamespaceChanged)
        ));
        assert_eq!(
            fs::read(parent.join("target")).unwrap(),
            b"replacement-path-canary"
        );
        assert_eq!(
            fs::read(parked.join("target")).unwrap(),
            if swap_stage == WorkspaceWriteStage::BeforeTargetPublish {
                OLD
            } else {
                NEW
            }
        );
    }
}

#[test]
fn unsafe_parent_permissions_and_precreated_auxiliary_entries_are_rejected() {
    let directory = TestDirectory::new("unsafe-parent");
    let parent = directory.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
    let workspace = ManagedWorkspace::open(
        directory.path(),
        id("workspace-permissions", WorkspaceId::new),
    )
    .unwrap();
    let result =
        workspace.inspect_expected_base(&WorkspaceRelativePathV1::new("parent/target").unwrap());
    assert!(matches!(
        result,
        Err(WorkspaceFsError::UnsafeOwnershipOrPermissions)
    ));

    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let record = record(
        &workspace,
        "mutation-collision",
        ManagedMutationOperation::Create,
        "parent/target",
    );
    let aux = parent.join(workspace.auxiliary_entry_name(&record));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(aux)
        .unwrap();
    let result = workspace.apply_or_reconcile(&record, Some(NEW), &mut |_| {});
    assert!(matches!(
        result,
        Err(WorkspaceFsError::AuxiliaryNameCollision)
    ));
    assert!(!parent.join("target").exists());
}
