use codepursuit::{
    ManagedWriteCommandIds, ManagedWriteOutcome, ManagedWriteRuntime, ManagedWriteStage,
};
use codepursuit_core::{
    AuthorizationDecision, CasSensitivity, EffectRecovery, ExpectedWorkspaceBaseV1, JournalCommit,
    MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationOperation, ManagedMutationRecoveryReason,
    PlannedEffect, ReducerAction, ReducerCommand, SemanticLedgerEntry, ToolIntent,
    ToolIntentBindingV1, ToolPrincipal, ToolPrincipalKind, ToolProposal, reduce,
};
use codepursuit_platform::{ManagedWorkspace, WorkspaceWriteStage};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CommandId, EffectId, ModelAttemptId, SessionId, ToolCallId,
    TurnId, WorkspaceId, WorkspaceMutationId,
};
use codepursuit_storage::{
    MutationBlobInput, PrepareMutationRequest, SqliteRuntimeJournal, WorkspaceRelativePathV1,
};
use rusqlite::OpenFlags;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const OLD: &[u8] = b"old durable bytes\n";
const NEW: &[u8] = b"new durable bytes\n";
const CHILD_POINT_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_POINT";
const CHILD_DATABASE_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_DATABASE";
const CHILD_CAS_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_CAS";
const CHILD_WORKSPACE_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_WORKSPACE";
const CHILD_SESSION_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_SESSION";
const CHILD_MUTATION_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_MUTATION";
const CHILD_MARKER_ENV: &str = "CODEPURSUIT_MANAGED_WRITE_CHILD_MARKER";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m1-managed-write-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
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

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let state = journal.projection().clone();
    let reduction = reduce(
        &state,
        ReducerCommand {
            expected_revision: state.revision(),
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                id(command, CommandId::new),
                state.revision(),
                reduction,
                ledger,
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

struct Fixture {
    root: TestDirectory,
    database: PathBuf,
    cas: PathBuf,
    workspace_root: PathBuf,
    session_id: SessionId,
    tool_call_id: ToolCallId,
    effect_id: EffectId,
    mutation_id: WorkspaceMutationId,
    request: PrepareMutationRequest,
}

impl Fixture {
    fn prepared(operation: ManagedMutationOperation) -> Self {
        let root = TestDirectory::new(operation.as_str());
        let database = root.0.join("runtime.sqlite3");
        let cas = root.0.join("cas");
        let workspace_root = root.0.join("workspace");
        fs::create_dir(&workspace_root).unwrap();
        fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
        let target = workspace_root.join("target.txt");
        if operation != ManagedMutationOperation::Create {
            fs::write(&target, OLD).unwrap();
        }
        let session_id = id("managed-session", SessionId::new);
        let turn_id = id("managed-turn", TurnId::new);
        let attempt_id = id("managed-attempt", ModelAttemptId::new);
        let tool_call_id = id("managed-call", ToolCallId::new);
        let effect_id = id("managed-effect", EffectId::new);
        let mutation_id = id("managed-mutation", WorkspaceMutationId::new);
        let workspace_id = id("managed-workspace", WorkspaceId::new);
        let workspace = ManagedWorkspace::open(&workspace_root, workspace_id.clone()).unwrap();
        let relative = WorkspaceRelativePathV1::new("target.txt").unwrap();
        let expected = workspace.inspect_expected_base(&relative).unwrap();
        let proposed =
            MutationBlobInput::new(NEW.to_vec(), "text/plain", CasSensitivity::Workspace).unwrap();
        let backup = if let ExpectedWorkspaceBaseV1::Existing { content, .. } = &expected {
            Some(
                MutationBlobInput::new(OLD.to_vec(), content.media_type(), content.sensitivity())
                    .unwrap(),
            )
        } else {
            None
        };
        let provisional = PrepareMutationRequest::new(
            mutation_id.clone(),
            workspace_id.clone(),
            relative.clone(),
            operation,
            expected.clone(),
            (operation != ManagedMutationOperation::Delete).then_some(proposed.clone()),
            backup.clone(),
            ToolIntentBindingV1::new(
                session_id.clone(),
                turn_id.clone(),
                attempt_id.clone(),
                tool_call_id.clone(),
                codepursuit_core::IntentDigest::new("placeholder").unwrap(),
                effect_id.clone(),
            ),
        )
        .unwrap();
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(ToolPrincipalKind::Builtin, "managed-write", workspace_id).unwrap(),
            MANAGED_MUTATION_OPERATION_NAME_V1,
            provisional.record().canonical_intent_arguments(),
            vec!["workspace:managed-workspace".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                effect_id.clone(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap();
        let request = PrepareMutationRequest::new(
            mutation_id.clone(),
            id("managed-workspace", WorkspaceId::new),
            relative,
            operation,
            expected,
            (operation != ManagedMutationOperation::Delete).then_some(proposed),
            backup,
            ToolIntentBindingV1::new(
                session_id.clone(),
                turn_id.clone(),
                attempt_id.clone(),
                tool_call_id.clone(),
                intent.digest().clone(),
                effect_id.clone(),
            ),
        )
        .unwrap();

        let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
        journal.bind_cas_root(&cas).unwrap();
        journal.bind_workspace_root(workspace.binding()).unwrap();
        commit_action(
            &mut journal,
            "turn",
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                attachments: Vec::new(),
                turn_id: turn_id.clone(),
                source: codepursuit_core::TurnInputSource::User,
                input: "managed write".to_owned(),
            }],
        );
        commit_action(
            &mut journal,
            "attempt",
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
            Vec::new(),
        );
        commit_action(
            &mut journal,
            "proposal",
            ReducerAction::RecordToolProposal {
                attempt_id: attempt_id.clone(),
                proposal: ToolProposal::new(
                    tool_call_id.clone(),
                    "write_file",
                    request.record().canonical_intent_arguments(),
                )
                .unwrap(),
            },
            Vec::new(),
        );
        commit_action(
            &mut journal,
            "intent",
            ReducerAction::RecordToolIntent {
                attempt_id: attempt_id.clone(),
                intent: intent.clone(),
            },
            vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: ToolProposal::new(
                    tool_call_id.clone(),
                    "write_file",
                    request.record().canonical_intent_arguments(),
                )
                .unwrap(),
                intent: intent.clone(),
            }],
        );
        commit_action(
            &mut journal,
            "authorization",
            ReducerAction::ResolveToolAuthorization {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                decision: AuthorizationDecision::Allowed,
            },
            Vec::new(),
        );
        let approval_id = id("managed-approval", ApprovalId::new);
        commit_action(
            &mut journal,
            "approval-request",
            ReducerAction::RequestToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id: approval_id.clone(),
            },
            Vec::new(),
        );
        commit_action(
            &mut journal,
            "approval",
            ReducerAction::ResolveToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id: approval_id.clone(),
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            },
            vec![SemanticLedgerEntry::ApprovalResolved {
                turn_id,
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id,
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            }],
        );
        commit_action(
            &mut journal,
            "effect-prepare",
            ReducerAction::PrepareToolEffect {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                effect_id: effect_id.clone(),
            },
            Vec::new(),
        );
        let revision = journal.projection().revision();
        journal
            .prepare_managed_mutation(
                &cas,
                id("mutation-prepare", CommandId::new),
                revision,
                &request,
            )
            .unwrap();
        drop(journal);

        Self {
            root,
            database,
            cas,
            workspace_root,
            session_id,
            tool_call_id,
            effect_id,
            mutation_id,
            request,
        }
    }

    fn commands(&self) -> ManagedWriteCommandIds {
        managed_commands()
    }
}

fn workspace_stage_name(stage: WorkspaceWriteStage) -> &'static str {
    match stage {
        WorkspaceWriteStage::WorkspaceNamespaceValidated => "WorkspaceNamespaceValidated",
        WorkspaceWriteStage::ParentDirectoryResolved => "ParentDirectoryResolved",
        WorkspaceWriteStage::ExpectedBaseValidated => "ExpectedBaseValidated",
        WorkspaceWriteStage::MoveFileSynced => "MoveFileSynced",
        WorkspaceWriteStage::StagingFileCreated => "StagingFileCreated",
        WorkspaceWriteStage::StagingContentWritten => "StagingContentWritten",
        WorkspaceWriteStage::StagingFileSynced => "StagingFileSynced",
        WorkspaceWriteStage::StagingContentVerified => "StagingContentVerified",
        WorkspaceWriteStage::StagingDirectorySynced => "StagingDirectorySynced",
        WorkspaceWriteStage::BeforeTargetPublish => "BeforeTargetPublish",
        WorkspaceWriteStage::TargetAtomicallyPublished => "TargetAtomicallyPublished",
        WorkspaceWriteStage::TargetDirectorySynced => "TargetDirectorySynced",
        WorkspaceWriteStage::FinalTargetVerified => "FinalTargetVerified",
        WorkspaceWriteStage::SupersededEntryVerified => "SupersededEntryVerified",
        WorkspaceWriteStage::SupersededEntryRemoved => "SupersededEntryRemoved",
        WorkspaceWriteStage::FinalizationDirectorySynced => "FinalizationDirectorySynced",
    }
}

fn managed_stage_name(stage: ManagedWriteStage) -> String {
    match stage {
        ManagedWriteStage::Filesystem(stage) => {
            format!("Filesystem:{}", workspace_stage_name(stage))
        }
        ManagedWriteStage::EffectStartDurable => "EffectStartDurable".to_owned(),
        ManagedWriteStage::FilesystemTargetDurable => "FilesystemTargetDurable".to_owned(),
        ManagedWriteStage::MutationAppliedDurable => "MutationAppliedDurable".to_owned(),
        ManagedWriteStage::FilesystemFinalized => "FilesystemFinalized".to_owned(),
        ManagedWriteStage::MutationFinalizedDurable => "MutationFinalizedDurable".to_owned(),
        ManagedWriteStage::MutationConflictDurable => "MutationConflictDurable".to_owned(),
        ManagedWriteStage::MutationRecoveryRequiredDurable => {
            "MutationRecoveryRequiredDurable".to_owned()
        }
        ManagedWriteStage::EffectOutcomeDurable => "EffectOutcomeDurable".to_owned(),
        ManagedWriteStage::ToolOutcomeDurable => "ToolOutcomeDurable".to_owned(),
        ManagedWriteStage::TurnRecoveryRequiredDurable => "TurnRecoveryRequiredDurable".to_owned(),
    }
}

fn persist_marker_and_exit(marker: &Path) -> ! {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker)
        .unwrap();
    file.write_all(b"managed-write-crash-boundary\n").unwrap();
    file.sync_all().unwrap();
    fs::File::open(marker.parent().unwrap())
        .unwrap()
        .sync_all()
        .unwrap();
    std::process::exit(91)
}

#[test]
fn managed_write_crash_child() {
    let Ok(point) = std::env::var(CHILD_POINT_ENV) else {
        return;
    };
    let database = PathBuf::from(std::env::var_os(CHILD_DATABASE_ENV).unwrap());
    let cas = PathBuf::from(std::env::var_os(CHILD_CAS_ENV).unwrap());
    let workspace_root = PathBuf::from(std::env::var_os(CHILD_WORKSPACE_ENV).unwrap());
    let marker = PathBuf::from(std::env::var_os(CHILD_MARKER_ENV).unwrap());
    let session_id = SessionId::new(std::env::var(CHILD_SESSION_ENV).unwrap()).unwrap();
    let mutation_id = WorkspaceMutationId::new(std::env::var(CHILD_MUTATION_ENV).unwrap()).unwrap();
    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let workspace_id = journal
        .projection()
        .managed_mutations()
        .iter()
        .find(|record| record.mutation_id() == &mutation_id)
        .unwrap()
        .workspace_id()
        .clone();
    let workspace = ManagedWorkspace::open(&workspace_root, workspace_id).unwrap();

    let runtime_marker = marker.clone();
    let runtime_point = point.clone();
    let mut observer = |stage| {
        let observed = format!("runtime:{}", managed_stage_name(stage));
        if runtime_point == observed {
            persist_marker_and_exit(&runtime_marker);
        }
    };
    let _ = ManagedWriteRuntime::execute_or_recover(
        &mut journal,
        &cas,
        &workspace,
        &mutation_id,
        &managed_commands(),
        Some(&mut observer),
    )
    .unwrap();
    panic!("managed-write child did not reach crash point {point}");
}

fn managed_commands() -> ManagedWriteCommandIds {
    ManagedWriteCommandIds::new(
        id("effect-start", CommandId::new),
        id("mutation-applied", CommandId::new),
        id("mutation-finalized", CommandId::new),
        id("mutation-settlement", CommandId::new),
        id("effect-outcome", CommandId::new),
        id("tool-outcome", CommandId::new),
        id("turn-terminal", CommandId::new),
    )
}

fn run_crash_child(fixture: &Fixture, point: &str) {
    let marker = fixture
        .root
        .0
        .join(format!("marker-{}", point.replace(':', "-")));
    let status = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("managed_write_crash_child")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env(CHILD_POINT_ENV, point)
        .env(CHILD_DATABASE_ENV, &fixture.database)
        .env(CHILD_CAS_ENV, &fixture.cas)
        .env(CHILD_WORKSPACE_ENV, &fixture.workspace_root)
        .env(CHILD_SESSION_ENV, fixture.session_id.as_str())
        .env(CHILD_MUTATION_ENV, fixture.mutation_id.as_str())
        .env(CHILD_MARKER_ENV, &marker)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(91), "{point}");
    assert_eq!(fs::read(marker).unwrap(), b"managed-write-crash-boundary\n");
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawDatabaseSnapshot {
    projection: (i64, i64),
    commands: Vec<(String, i64, i64, i64, i64)>,
    events: Vec<(i64, String, String)>,
    phases: Vec<(i64, String, String, String)>,
    ledger: Vec<(String, i64, String)>,
}

fn raw_database_snapshot(path: &Path, session_id: &SessionId) -> RawDatabaseSnapshot {
    let connection =
        rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let projection = connection
        .query_row(
            "SELECT revision, last_event_sequence FROM runtime_projection WHERE session_id = ?1",
            [session_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let commands = connection
        .prepare(
            "SELECT command_id, base_revision, next_revision, event_count, ledger_count
             FROM runtime_commands WHERE session_id = ?1 ORDER BY next_revision",
        )
        .unwrap()
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let events = connection
        .prepare(
            "SELECT sequence, command_id, payload_json
             FROM execution_events WHERE session_id = ?1 ORDER BY sequence",
        )
        .unwrap()
        .query_map([session_id.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let phases = connection
        .prepare(
            "SELECT ordinal, phase, command_id, event_id FROM managed_mutation_phases
             WHERE session_id = ?1 ORDER BY mutation_id, ordinal",
        )
        .unwrap()
        .query_map([session_id.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut ledger = connection
        .prepare(
            "SELECT command_id, ordinal, payload_json
             FROM semantic_ledger WHERE session_id = ?1 ORDER BY command_id, ordinal",
        )
        .unwrap();
    let ledger = ledger
        .query_map([session_id.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    RawDatabaseSnapshot {
        projection,
        commands,
        events,
        phases,
        ledger,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawFileSnapshot {
    bytes: Vec<u8>,
    device: u64,
    inode: u64,
    links: u64,
    mode: u32,
}

fn raw_file_snapshot(path: &Path) -> Option<RawFileSnapshot> {
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(RawFileSnapshot {
        bytes: fs::read(path).unwrap(),
        device: metadata.dev(),
        inode: metadata.ino(),
        links: metadata.nlink(),
        mode: metadata.mode(),
    })
}

fn assert_raw_file_bytes(path: &Path, expected: Option<&[u8]>, context: &str) {
    let observed = raw_file_snapshot(path);
    match (observed, expected) {
        (None, None) => {}
        (Some(observed), Some(expected)) => {
            assert_eq!(observed.bytes, expected, "{context}: unexpected bytes");
            assert_eq!(observed.links, 1, "{context}: unexpected link count");
            assert_eq!(
                observed.mode & 0o170000,
                0o100000,
                "{context}: expected a regular file"
            );
        }
        (observed, expected) => panic!(
            "{context}: raw filesystem presence mismatch: observed={}, expected={}",
            observed.is_some(),
            expected.is_some()
        ),
    }
}

fn assert_raw_workspace_boundary(
    operation: ManagedMutationOperation,
    point: &str,
    target: &Path,
    auxiliary: &Path,
) {
    let published = point.contains("TargetAtomicallyPublished")
        || point.contains("TargetDirectorySynced")
        || point.contains("FinalTargetVerified")
        || point.contains("SupersededEntry")
        || point.contains("FinalizationDirectorySynced");
    let auxiliary_removed =
        point.contains("SupersededEntryRemoved") || point.contains("FinalizationDirectorySynced");
    let staging_created = point.contains("StagingFileCreated");
    let staging_populated = point.contains("StagingContentWritten")
        || point.contains("StagingFileSynced")
        || point.contains("StagingContentVerified")
        || point.contains("StagingDirectorySynced")
        || point.contains("BeforeTargetPublish");

    let target_bytes = if published {
        match operation {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => Some(NEW),
            ManagedMutationOperation::Delete => None,
            ManagedMutationOperation::Move => unreachable!("legacy matrix excludes Move"),
        }
    } else {
        match operation {
            ManagedMutationOperation::Create => None,
            ManagedMutationOperation::Replace | ManagedMutationOperation::Delete => Some(OLD),
            ManagedMutationOperation::Move => unreachable!("legacy matrix excludes Move"),
        }
    };
    let auxiliary_bytes = if published {
        match operation {
            ManagedMutationOperation::Create => None,
            ManagedMutationOperation::Replace | ManagedMutationOperation::Delete
                if !auxiliary_removed =>
            {
                Some(OLD)
            }
            ManagedMutationOperation::Replace | ManagedMutationOperation::Delete => None,
            ManagedMutationOperation::Move => unreachable!("legacy matrix excludes Move"),
        }
    } else if staging_created {
        Some(&[][..])
    } else if staging_populated && operation != ManagedMutationOperation::Delete {
        Some(NEW)
    } else {
        None
    };

    assert_raw_file_bytes(
        target,
        target_bytes,
        &format!("{operation:?} {point} target"),
    );
    assert_raw_file_bytes(
        auxiliary,
        auxiliary_bytes,
        &format!("{operation:?} {point} auxiliary"),
    );
}

fn assert_raw_runtime_handoff(point: &str, target: &Path, auxiliary: &Path) {
    let filesystem_applied = !point.ends_with("EffectStartDurable");
    let filesystem_finalized = point.ends_with("FilesystemFinalized")
        || point.ends_with("MutationFinalizedDurable")
        || point.ends_with("EffectOutcomeDurable")
        || point.ends_with("ToolOutcomeDurable");
    assert_raw_file_bytes(
        target,
        Some(if filesystem_applied { NEW } else { OLD }),
        &format!("{point} target"),
    );
    assert_raw_file_bytes(
        auxiliary,
        (filesystem_applied && !filesystem_finalized).then_some(OLD),
        &format!("{point} auxiliary"),
    );
}

fn recover_once(fixture: &Fixture) -> ManagedWriteOutcome {
    let mut journal =
        SqliteRuntimeJournal::open(&fixture.database, fixture.session_id.clone()).unwrap();
    let workspace = ManagedWorkspace::open(
        &fixture.workspace_root,
        fixture.request.record().workspace_id().clone(),
    )
    .unwrap();
    ManagedWriteRuntime::execute_or_recover(
        &mut journal,
        &fixture.cas,
        &workspace,
        &fixture.mutation_id,
        &managed_commands(),
        None,
    )
    .unwrap()
}

#[test]
fn create_replace_delete_settle_before_exposing_one_canonical_outcome() {
    for operation in [
        ManagedMutationOperation::Create,
        ManagedMutationOperation::Replace,
        ManagedMutationOperation::Delete,
    ] {
        let fixture = Fixture::prepared(operation);
        let mut journal =
            SqliteRuntimeJournal::open(&fixture.database, fixture.session_id.clone()).unwrap();
        let workspace = ManagedWorkspace::open(
            &fixture.workspace_root,
            fixture.request.record().workspace_id().clone(),
        )
        .unwrap();
        let outcome = ManagedWriteRuntime::execute_or_recover(
            &mut journal,
            &fixture.cas,
            &workspace,
            &fixture.mutation_id,
            &fixture.commands(),
            None,
        )
        .unwrap();
        assert!(matches!(outcome, ManagedWriteOutcome::Finalized(_)));
        let phase = journal
            .managed_mutation_phase(&fixture.mutation_id)
            .unwrap();
        assert_eq!(phase, codepursuit_core::ManagedMutationPhase::Finalized);

        drop(journal);
        let mut reopened =
            SqliteRuntimeJournal::open(&fixture.database, fixture.session_id.clone()).unwrap();
        let repeated = ManagedWriteRuntime::execute_or_recover(
            &mut reopened,
            &fixture.cas,
            &workspace,
            &fixture.mutation_id,
            &fixture.commands(),
            None,
        )
        .unwrap();
        assert!(matches!(repeated, ManagedWriteOutcome::AlreadyFinalized(_)));
        let tool_call = reopened
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()
            .iter()
            .find(|call| call.tool_call_id() == &fixture.tool_call_id)
            .unwrap();
        assert!(tool_call.committed_outcome().is_some());
        let effect = tool_call
            .effects()
            .iter()
            .find(|effect| effect.effect_id() == &fixture.effect_id)
            .unwrap();
        assert_eq!(
            effect.phase(),
            codepursuit_core::ToolEffectPhase::OutcomeRecorded(
                codepursuit_protocol::EffectOutcome::Applied
            )
        );
    }
}

#[test]
fn process_death_after_atomic_publication_recovers_without_a_duplicate_write() {
    for operation in [
        ManagedMutationOperation::Create,
        ManagedMutationOperation::Replace,
        ManagedMutationOperation::Delete,
    ] {
        let fixture = Fixture::prepared(operation);
        let workspace = ManagedWorkspace::open(
            &fixture.workspace_root,
            fixture.request.record().workspace_id().clone(),
        )
        .unwrap();
        let auxiliary = fixture
            .workspace_root
            .join(workspace.auxiliary_entry_name(fixture.request.record()));
        drop(workspace);

        run_crash_child(&fixture, "runtime:FilesystemTargetDurable");

        let before_reopen = raw_database_snapshot(&fixture.database, &fixture.session_id);
        assert_eq!(
            before_reopen
                .phases
                .iter()
                .map(|phase| phase.1.as_str())
                .collect::<Vec<_>>(),
            vec!["prepared"],
            "{operation:?}"
        );
        assert!(
            before_reopen
                .events
                .iter()
                .any(|event| event.2.contains("ToolEffectExecutionStarted"))
        );
        assert!(
            !before_reopen
                .events
                .iter()
                .any(|event| event.2.contains("WorkspaceMutationApplied"))
        );

        let target = fixture.workspace_root.join("target.txt");
        let target_before_recovery = raw_file_snapshot(&target);
        match operation {
            ManagedMutationOperation::Create => {
                assert_eq!(target_before_recovery.as_ref().unwrap().bytes, NEW);
                assert!(raw_file_snapshot(&auxiliary).is_none());
            }
            ManagedMutationOperation::Replace => {
                assert_eq!(target_before_recovery.as_ref().unwrap().bytes, NEW);
                assert_eq!(raw_file_snapshot(&auxiliary).unwrap().bytes, OLD);
            }
            ManagedMutationOperation::Delete => {
                assert!(target_before_recovery.is_none());
                assert_eq!(raw_file_snapshot(&auxiliary).unwrap().bytes, OLD);
            }
            ManagedMutationOperation::Move => unreachable!("legacy matrix excludes Move"),
        }

        let first = recover_once(&fixture);
        match operation {
            ManagedMutationOperation::Create => assert!(matches!(
                first,
                ManagedWriteOutcome::RecoveryRequired {
                    reason: ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
                    ..
                }
            )),
            ManagedMutationOperation::Replace | ManagedMutationOperation::Delete => {
                assert!(matches!(first, ManagedWriteOutcome::Finalized(_)))
            }
            ManagedMutationOperation::Move => unreachable!("legacy matrix excludes Move"),
        }
        let database_after_first = raw_database_snapshot(&fixture.database, &fixture.session_id);
        let target_after_first = raw_file_snapshot(&target);
        let auxiliary_after_first = raw_file_snapshot(&auxiliary);

        let second = recover_once(&fixture);
        match operation {
            ManagedMutationOperation::Create => assert!(matches!(
                second,
                ManagedWriteOutcome::RecoveryRequired {
                    reason: ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
                    ..
                }
            )),
            ManagedMutationOperation::Replace | ManagedMutationOperation::Delete => {
                assert!(matches!(second, ManagedWriteOutcome::AlreadyFinalized(_)))
            }
            ManagedMutationOperation::Move => unreachable!("legacy matrix excludes Move"),
        }
        assert_eq!(
            raw_database_snapshot(&fixture.database, &fixture.session_id),
            database_after_first
        );
        assert_eq!(raw_file_snapshot(&target), target_after_first);
        assert_eq!(raw_file_snapshot(&auxiliary), auxiliary_after_first);
        if let (Some(before), Some(after)) = (target_before_recovery, target_after_first) {
            assert_eq!((before.device, before.inode), (after.device, after.inode));
        }
    }
}

#[test]
fn representative_workspace_boundaries_reopen_to_one_stable_settlement() {
    let cases = [
        (
            ManagedMutationOperation::Create,
            "runtime:Filesystem:StagingFileSynced",
            false,
            false,
        ),
        (
            ManagedMutationOperation::Create,
            "runtime:Filesystem:TargetAtomicallyPublished",
            false,
            true,
        ),
        (
            ManagedMutationOperation::Replace,
            "runtime:Filesystem:BeforeTargetPublish",
            false,
            false,
        ),
        (
            ManagedMutationOperation::Replace,
            "runtime:Filesystem:TargetAtomicallyPublished",
            false,
            false,
        ),
        (
            ManagedMutationOperation::Replace,
            "runtime:Filesystem:SupersededEntryRemoved",
            true,
            false,
        ),
        (
            ManagedMutationOperation::Delete,
            "runtime:Filesystem:TargetAtomicallyPublished",
            false,
            false,
        ),
        (
            ManagedMutationOperation::Delete,
            "runtime:Filesystem:FinalizationDirectorySynced",
            true,
            false,
        ),
    ];

    for (operation, point, applied_phase_durable, recovery_expected) in cases {
        let fixture = Fixture::prepared(operation);
        let workspace = ManagedWorkspace::open(
            &fixture.workspace_root,
            fixture.request.record().workspace_id().clone(),
        )
        .unwrap();
        let target = fixture.workspace_root.join("target.txt");
        let auxiliary = fixture
            .workspace_root
            .join(workspace.auxiliary_entry_name(fixture.request.record()));
        drop(workspace);

        run_crash_child(&fixture, point);

        let database_before_reopen = raw_database_snapshot(&fixture.database, &fixture.session_id);
        assert_eq!(
            database_before_reopen.phases.len(),
            if applied_phase_durable { 2 } else { 1 },
            "{operation:?} {point}"
        );
        assert_raw_workspace_boundary(operation, point, &target, &auxiliary);

        let first = recover_once(&fixture);
        if recovery_expected {
            assert!(
                matches!(first, ManagedWriteOutcome::RecoveryRequired { .. }),
                "{operation:?} {point}: {first:?}"
            );
        } else {
            assert!(
                matches!(first, ManagedWriteOutcome::Finalized(_)),
                "{operation:?} {point}: {first:?}"
            );
        }
        let database_after_first = raw_database_snapshot(&fixture.database, &fixture.session_id);
        let target_after_first = raw_file_snapshot(&target);
        let auxiliary_after_first = raw_file_snapshot(&auxiliary);

        let second = recover_once(&fixture);
        match &first {
            ManagedWriteOutcome::Finalized(_) => {
                assert!(matches!(second, ManagedWriteOutcome::AlreadyFinalized(_)))
            }
            ManagedWriteOutcome::RecoveryRequired { .. } => assert_eq!(second, first),
            other => panic!("unexpected first settlement at {operation:?} {point}: {other:?}"),
        }
        assert_eq!(
            raw_database_snapshot(&fixture.database, &fixture.session_id),
            database_after_first,
            "{operation:?} {point} appended facts on repeated recovery"
        );
        assert_eq!(
            raw_file_snapshot(&target),
            target_after_first,
            "{operation:?} {point} rewrote the target on repeated recovery"
        );
        assert_eq!(
            raw_file_snapshot(&auxiliary),
            auxiliary_after_first,
            "{operation:?} {point} changed the auxiliary on repeated recovery"
        );
    }
}

#[test]
fn runtime_phase_handoffs_reopen_without_repeating_the_managed_write() {
    for (point, expected_phases) in [
        ("runtime:EffectStartDurable", 1),
        ("runtime:FilesystemTargetDurable", 1),
        ("runtime:MutationAppliedDurable", 2),
        ("runtime:ToolOutcomeDurable", 3),
    ] {
        let fixture = Fixture::prepared(ManagedMutationOperation::Replace);
        let workspace = ManagedWorkspace::open(
            &fixture.workspace_root,
            fixture.request.record().workspace_id().clone(),
        )
        .unwrap();
        let target = fixture.workspace_root.join("target.txt");
        let auxiliary = fixture
            .workspace_root
            .join(workspace.auxiliary_entry_name(fixture.request.record()));
        drop(workspace);

        run_crash_child(&fixture, point);
        let before_reopen = raw_database_snapshot(&fixture.database, &fixture.session_id);
        assert_eq!(before_reopen.phases.len(), expected_phases, "{point}");
        assert_raw_runtime_handoff(point, &target, &auxiliary);

        let first = recover_once(&fixture);
        assert!(
            matches!(
                first,
                ManagedWriteOutcome::Finalized(_) | ManagedWriteOutcome::AlreadyFinalized(_)
            ),
            "{point}: {first:?}"
        );
        let database_after_first = raw_database_snapshot(&fixture.database, &fixture.session_id);
        let target_after_first = raw_file_snapshot(&target);
        let auxiliary_after_first = raw_file_snapshot(&auxiliary);

        assert!(matches!(
            recover_once(&fixture),
            ManagedWriteOutcome::AlreadyFinalized(_)
        ));
        assert_eq!(
            raw_database_snapshot(&fixture.database, &fixture.session_id),
            database_after_first,
            "{point} appended facts on repeated recovery"
        );
        assert_eq!(raw_file_snapshot(&target), target_after_first, "{point}");
        assert_eq!(
            raw_file_snapshot(&auxiliary),
            auxiliary_after_first,
            "{point}"
        );
    }
}

#[test]
fn conflict_and_recovery_handoffs_reopen_to_the_same_structured_settlement() {
    let conflict = Fixture::prepared(ManagedMutationOperation::Replace);
    let conflict_target = conflict.workspace_root.join("target.txt");
    fs::write(&conflict_target, b"external-conflict-canary\n").unwrap();
    run_crash_child(&conflict, "runtime:MutationConflictDurable");
    assert_eq!(
        raw_file_snapshot(&conflict_target).unwrap().bytes,
        b"external-conflict-canary\n"
    );
    let conflict_workspace = ManagedWorkspace::open(
        &conflict.workspace_root,
        conflict.request.record().workspace_id().clone(),
    )
    .unwrap();
    let conflict_auxiliary = conflict
        .workspace_root
        .join(conflict_workspace.auxiliary_entry_name(conflict.request.record()));
    drop(conflict_workspace);
    assert_raw_file_bytes(
        &conflict_auxiliary,
        None,
        "conflict handoff auxiliary before production reopen",
    );
    let conflict_before_reopen = raw_database_snapshot(&conflict.database, &conflict.session_id);
    assert!(
        conflict_before_reopen
            .events
            .iter()
            .any(|event| event.2.contains("WorkspaceMutationConflictRecorded"))
    );
    assert!(
        !conflict_before_reopen
            .events
            .iter()
            .any(|event| event.2.contains("ToolEffectOutcomeRecorded"))
    );
    let first_conflict = recover_once(&conflict);
    assert!(matches!(
        first_conflict,
        ManagedWriteOutcome::Conflict { .. }
    ));
    let conflict_after_first = raw_database_snapshot(&conflict.database, &conflict.session_id);
    assert_eq!(recover_once(&conflict), first_conflict);
    assert_eq!(
        raw_database_snapshot(&conflict.database, &conflict.session_id),
        conflict_after_first
    );
    assert_eq!(
        raw_file_snapshot(&conflict_target).unwrap().bytes,
        b"external-conflict-canary\n"
    );

    for point in [
        "runtime:MutationRecoveryRequiredDurable",
        "runtime:TurnRecoveryRequiredDurable",
    ] {
        let recovery = Fixture::prepared(ManagedMutationOperation::Create);
        let workspace = ManagedWorkspace::open(
            &recovery.workspace_root,
            recovery.request.record().workspace_id().clone(),
        )
        .unwrap();
        let auxiliary = recovery
            .workspace_root
            .join(workspace.auxiliary_entry_name(recovery.request.record()));
        drop(workspace);
        run_crash_child(&recovery, "runtime:Filesystem:StagingFileCreated");
        assert_eq!(
            raw_file_snapshot(&auxiliary).unwrap().bytes,
            Vec::<u8>::new()
        );

        run_crash_child(&recovery, point);
        let before_reopen = raw_database_snapshot(&recovery.database, &recovery.session_id);
        assert_raw_file_bytes(
            &recovery.workspace_root.join("target.txt"),
            None,
            &format!("{point} target before production reopen"),
        );
        assert_raw_file_bytes(
            &auxiliary,
            Some(&[]),
            &format!("{point} auxiliary before production reopen"),
        );
        assert!(
            before_reopen
                .events
                .iter()
                .any(|event| event.2.contains("WorkspaceMutationRecoveryRequired"))
        );
        if point.ends_with("TurnRecoveryRequiredDurable") {
            assert!(
                before_reopen
                    .events
                    .iter()
                    .any(|event| event.2.contains("RecoveryRequired"))
            );
        }
        let first = recover_once(&recovery);
        assert!(matches!(
            first,
            ManagedWriteOutcome::RecoveryRequired { .. }
        ));
        let database_after_first = raw_database_snapshot(&recovery.database, &recovery.session_id);
        let auxiliary_after_first = raw_file_snapshot(&auxiliary);
        assert_eq!(recover_once(&recovery), first, "{point}");
        assert_eq!(
            raw_database_snapshot(&recovery.database, &recovery.session_id),
            database_after_first,
            "{point} appended facts on repeated recovery"
        );
        assert_eq!(
            raw_file_snapshot(&auxiliary),
            auxiliary_after_first,
            "{point}"
        );
        assert!(raw_file_snapshot(&recovery.workspace_root.join("target.txt")).is_none());
    }
}

#[test]
fn phase_api_is_the_only_commit_path_and_stale_handles_install_authoritative_state() {
    let fixture = Fixture::prepared(ManagedMutationOperation::Replace);
    let workspace = ManagedWorkspace::open(
        &fixture.workspace_root,
        fixture.request.record().workspace_id().clone(),
    )
    .unwrap();
    let mut first =
        SqliteRuntimeJournal::open(&fixture.database, fixture.session_id.clone()).unwrap();
    let mut stale =
        SqliteRuntimeJournal::open(&fixture.database, fixture.session_id.clone()).unwrap();
    commit_action(
        &mut first,
        "phase-test-effect-start",
        ReducerAction::StartToolEffect {
            attempt_id: fixture.request.record().tool_intent().attempt_id().clone(),
            tool_call_id: fixture
                .request
                .record()
                .tool_intent()
                .tool_call_id()
                .clone(),
            intent_digest: fixture
                .request
                .record()
                .tool_intent()
                .intent_digest()
                .clone(),
            effect_id: fixture.request.record().tool_intent().effect_id().clone(),
        },
        Vec::new(),
    );

    let before_bypass = raw_database_snapshot(&fixture.database, &fixture.session_id);
    let state = first.projection().clone();
    for (command_id, action) in [
        (
            "phase-bypass-applied",
            ReducerAction::RecordWorkspaceMutationApplied {
                mutation_id: fixture.mutation_id.clone(),
            },
        ),
        (
            "phase-bypass-conflict",
            ReducerAction::RecordWorkspaceMutationConflict {
                mutation_id: fixture.mutation_id.clone(),
                reason: codepursuit_core::ManagedMutationConflictReason::ExpectedBaseChanged,
            },
        ),
        (
            "phase-bypass-recovery",
            ReducerAction::RequireWorkspaceMutationRecovery {
                mutation_id: fixture.mutation_id.clone(),
                reason: ManagedMutationRecoveryReason::NamespaceChanged,
            },
        ),
    ] {
        let reduction = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap();
        assert!(matches!(
            first.commit(
                id(command_id, CommandId::new),
                state.revision(),
                reduction,
                Vec::new(),
            ),
            Err(codepursuit_storage::SqliteJournalError::ManagedMutationRequiresPhaseApi)
        ));
        assert_eq!(first.projection(), &state);
        assert_eq!(
            raw_database_snapshot(&fixture.database, &fixture.session_id),
            before_bypass
        );
    }

    let applied_revision = first.projection().revision();
    assert_eq!(
        first
            .record_managed_mutation_applied(
                id("phase-applied", CommandId::new),
                applied_revision,
                fixture.mutation_id.clone(),
                workspace.binding(),
            )
            .unwrap(),
        JournalCommit::Committed
    );
    let applied_state = first.projection().clone();
    let finalize = reduce(
        &applied_state,
        ReducerCommand {
            expected_revision: applied_state.revision(),
            action: ReducerAction::FinalizeWorkspaceMutation {
                mutation_id: fixture.mutation_id.clone(),
            },
        },
    )
    .unwrap();
    let before_finalize_bypass = raw_database_snapshot(&fixture.database, &fixture.session_id);
    assert!(matches!(
        first.commit(
            id("phase-bypass-finalized", CommandId::new),
            applied_state.revision(),
            finalize,
            Vec::new(),
        ),
        Err(codepursuit_storage::SqliteJournalError::ManagedMutationRequiresPhaseApi)
    ));
    assert_eq!(first.projection(), &applied_state);
    assert_eq!(
        raw_database_snapshot(&fixture.database, &fixture.session_id),
        before_finalize_bypass
    );
    let before_applied_retry = raw_database_snapshot(&fixture.database, &fixture.session_id);
    assert_eq!(
        stale
            .record_managed_mutation_applied(
                id("phase-applied", CommandId::new),
                applied_revision,
                fixture.mutation_id.clone(),
                workspace.binding(),
            )
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    assert_eq!(
        raw_database_snapshot(&fixture.database, &fixture.session_id),
        before_applied_retry
    );
    assert_eq!(stale.projection(), first.projection());

    let finalized_revision = stale.projection().revision();
    assert_eq!(
        stale
            .finalize_managed_mutation(
                id("phase-finalized", CommandId::new),
                finalized_revision,
                fixture.mutation_id.clone(),
                workspace.binding(),
            )
            .unwrap(),
        JournalCommit::Committed
    );
    let before_finalized_retry = raw_database_snapshot(&fixture.database, &fixture.session_id);
    assert_eq!(
        first
            .finalize_managed_mutation(
                id("phase-finalized", CommandId::new),
                finalized_revision,
                fixture.mutation_id.clone(),
                workspace.binding(),
            )
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    assert_eq!(
        raw_database_snapshot(&fixture.database, &fixture.session_id),
        before_finalized_retry
    );
    assert_eq!(first.projection(), stale.projection());
}

#[test]
fn settlement_reason_and_command_identity_are_exact_retry_facts() {
    let fixture = Fixture::prepared(ManagedMutationOperation::Create);
    let workspace = ManagedWorkspace::open(
        &fixture.workspace_root,
        fixture.request.record().workspace_id().clone(),
    )
    .unwrap();
    let mut journal =
        SqliteRuntimeJournal::open(&fixture.database, fixture.session_id.clone()).unwrap();
    commit_action(
        &mut journal,
        "settlement-effect-start",
        ReducerAction::StartToolEffect {
            attempt_id: fixture.request.record().tool_intent().attempt_id().clone(),
            tool_call_id: fixture
                .request
                .record()
                .tool_intent()
                .tool_call_id()
                .clone(),
            intent_digest: fixture
                .request
                .record()
                .tool_intent()
                .intent_digest()
                .clone(),
            effect_id: fixture.request.record().tool_intent().effect_id().clone(),
        },
        Vec::new(),
    );
    let revision = journal.projection().revision();
    let command_id = id("settlement-exact", CommandId::new);
    assert_eq!(
        journal
            .record_managed_mutation_conflict(
                command_id.clone(),
                revision,
                fixture.mutation_id.clone(),
                workspace.binding(),
                codepursuit_core::ManagedMutationConflictReason::ExpectedBaseChanged,
            )
            .unwrap(),
        JournalCommit::Committed
    );
    assert_eq!(
        journal
            .record_managed_mutation_conflict(
                command_id.clone(),
                revision,
                fixture.mutation_id.clone(),
                workspace.binding(),
                codepursuit_core::ManagedMutationConflictReason::ExpectedBaseChanged,
            )
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    let baseline = raw_database_snapshot(&fixture.database, &fixture.session_id);
    assert!(matches!(
        journal.require_managed_mutation_recovery(
            command_id.clone(),
            revision,
            fixture.mutation_id.clone(),
            workspace.binding(),
            ManagedMutationRecoveryReason::NamespaceChanged,
        ),
        Err(codepursuit_storage::SqliteJournalError::CommandIdConflict { .. })
    ));
    assert!(matches!(
        journal.record_managed_mutation_conflict(
            command_id,
            revision,
            id("other-mutation", WorkspaceMutationId::new),
            workspace.binding(),
            codepursuit_core::ManagedMutationConflictReason::ExpectedBaseChanged,
        ),
        Err(codepursuit_storage::SqliteJournalError::CommandIdConflict { .. })
    ));
    assert!(matches!(
        journal.record_managed_mutation_conflict(
            id("settlement-exact", CommandId::new),
            codepursuit_protocol::Revision(revision.0 - 1),
            fixture.mutation_id.clone(),
            workspace.binding(),
            codepursuit_core::ManagedMutationConflictReason::ExpectedBaseChanged,
        ),
        Err(codepursuit_storage::SqliteJournalError::CommandIdConflict { .. })
    ));
    assert_eq!(
        raw_database_snapshot(&fixture.database, &fixture.session_id),
        baseline
    );

    let recovery_fixture = Fixture::prepared(ManagedMutationOperation::Create);
    let recovery_workspace = ManagedWorkspace::open(
        &recovery_fixture.workspace_root,
        recovery_fixture.request.record().workspace_id().clone(),
    )
    .unwrap();
    let mut recovery_journal = SqliteRuntimeJournal::open(
        &recovery_fixture.database,
        recovery_fixture.session_id.clone(),
    )
    .unwrap();
    commit_action(
        &mut recovery_journal,
        "recovery-reason-effect-start",
        ReducerAction::StartToolEffect {
            attempt_id: recovery_fixture
                .request
                .record()
                .tool_intent()
                .attempt_id()
                .clone(),
            tool_call_id: recovery_fixture
                .request
                .record()
                .tool_intent()
                .tool_call_id()
                .clone(),
            intent_digest: recovery_fixture
                .request
                .record()
                .tool_intent()
                .intent_digest()
                .clone(),
            effect_id: recovery_fixture
                .request
                .record()
                .tool_intent()
                .effect_id()
                .clone(),
        },
        Vec::new(),
    );
    let recovery_revision = recovery_journal.projection().revision();
    let recovery_command = id("recovery-reason-exact", CommandId::new);
    assert_eq!(
        recovery_journal
            .require_managed_mutation_recovery(
                recovery_command.clone(),
                recovery_revision,
                recovery_fixture.mutation_id.clone(),
                recovery_workspace.binding(),
                ManagedMutationRecoveryReason::DirectoryDurabilityUnknown,
            )
            .unwrap(),
        JournalCommit::Committed
    );
    let recovery_baseline =
        raw_database_snapshot(&recovery_fixture.database, &recovery_fixture.session_id);
    assert!(matches!(
        recovery_journal.require_managed_mutation_recovery(
            recovery_command,
            recovery_revision,
            recovery_fixture.mutation_id.clone(),
            recovery_workspace.binding(),
            ManagedMutationRecoveryReason::NamespaceChanged,
        ),
        Err(codepursuit_storage::SqliteJournalError::CommandIdConflict { .. })
    ));
    assert_eq!(
        raw_database_snapshot(&recovery_fixture.database, &recovery_fixture.session_id),
        recovery_baseline
    );
}
