use codepursuit_core::{
    AuthorizationDecision, CasSensitivity, EffectRecovery, ExpectedWorkspaceBaseV1, IntentDigest,
    JournalCommit, MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationOperation,
    ManagedMutationStatus, PlannedEffect, PlatformFileIdentityV1, ReducerAction, ReducerCommand,
    SemanticLedgerEntry, ToolIntent, ToolIntentBindingV1, ToolPrincipal, ToolPrincipalKind,
    ToolProposal, WorkspaceRootBindingV1, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CANONICAL_DIGEST_INPUT_VERSION_V1, CommandId,
    DURABLE_EVENT_SCHEMA_VERSION, EffectId, ModelAttemptId, Revision, SessionId, ToolCallId,
    TurnId, WorkspaceId, WorkspaceMutationId,
};
use codepursuit_storage::{
    BlobRole, CasPublishStage, MutationBlobInput, MutationPrepareStage, OrphanBlob, PendingBlob,
    PendingMutation, PrepareMutationOutcome, PrepareMutationRequest, SqliteJournalError,
    SqliteRuntimeJournal, StartupRecoveryReport, WorkspaceRelativePathV1,
};
use rusqlite::{Connection, OpenFlags};
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const CHILD_STAGE_ENV: &str = "CODEPURSUIT_CAS_MUTATION_CHILD_STAGE";
const DATABASE_ENV: &str = "CODEPURSUIT_CAS_MUTATION_DATABASE";
const CAS_ROOT_ENV: &str = "CODEPURSUIT_CAS_MUTATION_ROOT";
const MARKER_ENV: &str = "CODEPURSUIT_CAS_MUTATION_MARKER";
const PROPOSED_BYTES: &[u8] = b"new managed workspace bytes\n";
const BACKUP_BYTES: &[u8] = b"old managed workspace bytes\n";
const PROPOSED_DIGEST: &str = "5569656696110f7830d9fc04a7f3eec2219d6a7e6d3508416ad897d3c6ca0ae6";
const BACKUP_DIGEST: &str = "01ce541b36d051a8adcec76ed9d3cac7a88698d7739c94ff35994cb8c583e338";
const SEED_REVISION: Revision = Revision(8);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m1-cas-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn id<T>(
    value: &str,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value.to_owned()).unwrap()
}

fn fixture_ids() -> (
    SessionId,
    TurnId,
    ModelAttemptId,
    ToolCallId,
    EffectId,
    WorkspaceMutationId,
) {
    (
        id("mutation-session", SessionId::new),
        id("mutation-turn", TurnId::new),
        id("mutation-attempt", ModelAttemptId::new),
        id("mutation-tool-call", ToolCallId::new),
        id("mutation-effect", EffectId::new),
        id("mutation-id", WorkspaceMutationId::new),
    )
}

fn fixture_request() -> (PrepareMutationRequest, ToolIntent) {
    let (session_id, turn_id, attempt_id, tool_call_id, effect_id, mutation_id) = fixture_ids();
    let proposed = MutationBlobInput::new(
        PROPOSED_BYTES.to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let backup = MutationBlobInput::new(
        BACKUP_BYTES.to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    assert_eq!(
        proposed.reference().digest().to_lower_hex(),
        PROPOSED_DIGEST
    );
    assert_eq!(backup.reference().digest().to_lower_hex(), BACKUP_DIGEST);
    let expected_base = ExpectedWorkspaceBaseV1::Existing {
        identity: PlatformFileIdentityV1::new(b"linux-statx-v1:fixture".to_vec()).unwrap(),
        content: backup.reference(),
    };
    let placeholder = ToolIntentBindingV1::new(
        session_id.clone(),
        turn_id.clone(),
        attempt_id.clone(),
        tool_call_id.clone(),
        IntentDigest::new("placeholder-only-for-canonical-argument-construction").unwrap(),
        effect_id.clone(),
    );
    let provisional = PrepareMutationRequest::new(
        mutation_id.clone(),
        id("workspace-one", WorkspaceId::new),
        WorkspaceRelativePathV1::new("src/lib.rs").unwrap(),
        ManagedMutationOperation::Replace,
        expected_base.clone(),
        Some(proposed.clone()),
        Some(backup.clone()),
        placeholder,
    )
    .unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "managed-write",
            id("workspace-one", WorkspaceId::new),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec![
            "workspace:workspace-one".to_owned(),
            "path:src/lib.rs".to_owned(),
        ],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let binding = ToolIntentBindingV1::new(
        session_id,
        turn_id,
        attempt_id,
        tool_call_id,
        intent.digest().clone(),
        effect_id,
    );
    assert_eq!(
        intent.digest().as_str(),
        "sha256:0154ba468c237d2b4a82dbd4ba66aa11978253c955ca9be6389b06d845c2891e",
        "canonical ToolIntent v1 digest includes its principal"
    );
    let request = PrepareMutationRequest::new(
        mutation_id,
        id("workspace-one", WorkspaceId::new),
        WorkspaceRelativePathV1::new("src/lib.rs").unwrap(),
        ManagedMutationOperation::Replace,
        expected_base,
        Some(proposed),
        Some(backup),
        binding,
    )
    .unwrap();
    assert_eq!(
        intent.normalized_arguments(),
        request.record().canonical_intent_arguments()
    );
    (request, intent)
}

fn fixture_move_request() -> (PrepareMutationRequest, ToolIntent) {
    let (session_id, turn_id, attempt_id, tool_call_id, effect_id, mutation_id) = fixture_ids();
    let backup = MutationBlobInput::new(
        BACKUP_BYTES.to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    assert_eq!(backup.reference().digest().to_lower_hex(), BACKUP_DIGEST);
    let expected_base = ExpectedWorkspaceBaseV1::Existing {
        identity: PlatformFileIdentityV1::new(b"linux-statx-v1:fixture".to_vec()).unwrap(),
        content: backup.reference(),
    };
    let workspace_id = id("workspace-one", WorkspaceId::new);
    let source = WorkspaceRelativePathV1::new("src/lib.rs").unwrap();
    let destination = WorkspaceRelativePathV1::new("src/module.rs").unwrap();
    let placeholder = ToolIntentBindingV1::new(
        session_id.clone(),
        turn_id.clone(),
        attempt_id.clone(),
        tool_call_id.clone(),
        IntentDigest::new("placeholder-only-for-canonical-argument-construction").unwrap(),
        effect_id.clone(),
    );
    let provisional = PrepareMutationRequest::new_move(
        mutation_id.clone(),
        workspace_id.clone(),
        source.clone(),
        destination.clone(),
        expected_base.clone(),
        backup.clone(),
        placeholder,
    )
    .unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "managed-write",
            workspace_id.clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec![
            "workspace:workspace-one".to_owned(),
            "path:src/lib.rs".to_owned(),
            "path:src/module.rs".to_owned(),
        ],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = PrepareMutationRequest::new_move(
        mutation_id,
        workspace_id,
        source,
        destination,
        expected_base,
        backup,
        ToolIntentBindingV1::new(
            session_id,
            turn_id,
            attempt_id,
            tool_call_id,
            intent.digest().clone(),
            effect_id,
        ),
    )
    .unwrap();
    assert_eq!(
        intent.normalized_arguments(),
        request.record().canonical_intent_arguments()
    );
    (request, intent)
}

fn second_session_request() -> (PrepareMutationRequest, ToolIntent) {
    let session_id = id("mutation-session-two", SessionId::new);
    let turn_id = id("mutation-turn-two", TurnId::new);
    let attempt_id = id("mutation-attempt-two", ModelAttemptId::new);
    let tool_call_id = id("mutation-tool-call-two", ToolCallId::new);
    let effect_id = id("mutation-effect-two", EffectId::new);
    let mutation_id = id("mutation-id-two", WorkspaceMutationId::new);
    let proposed = MutationBlobInput::new(
        b"session two live CAS bytes\n".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let placeholder = ToolIntentBindingV1::new(
        session_id.clone(),
        turn_id.clone(),
        attempt_id.clone(),
        tool_call_id.clone(),
        IntentDigest::new("second-session-placeholder").unwrap(),
        effect_id.clone(),
    );
    let provisional = PrepareMutationRequest::new(
        mutation_id.clone(),
        id("workspace-two", WorkspaceId::new),
        WorkspaceRelativePathV1::new("src/session-two.rs").unwrap(),
        ManagedMutationOperation::Create,
        ExpectedWorkspaceBaseV1::Absent,
        Some(proposed.clone()),
        None,
        placeholder,
    )
    .unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "managed-write",
            id("workspace-two", WorkspaceId::new),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec![
            "workspace:workspace-two".to_owned(),
            "path:src/session-two.rs".to_owned(),
        ],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = PrepareMutationRequest::new(
        mutation_id,
        id("workspace-two", WorkspaceId::new),
        WorkspaceRelativePathV1::new("src/session-two.rs").unwrap(),
        ManagedMutationOperation::Create,
        ExpectedWorkspaceBaseV1::Absent,
        Some(proposed),
        None,
        ToolIntentBindingV1::new(
            session_id,
            turn_id,
            attempt_id,
            tool_call_id,
            intent.digest().clone(),
            effect_id,
        ),
    )
    .unwrap();
    (request, intent)
}

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                id(command, CommandId::new),
                expected_revision,
                reduction,
                ledger,
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

fn create_seeded_store(database: &Path, cas_root: &Path) {
    let (request, intent) = fixture_request();
    create_seeded_store_with_request(database, cas_root, &request, &intent);
}

fn create_seeded_store_with_request(
    database: &Path,
    cas_root: &Path,
    request: &PrepareMutationRequest,
    intent: &ToolIntent,
) {
    let mut journal = SqliteRuntimeJournal::create(
        database,
        request.record().tool_intent().session_id().clone(),
    )
    .unwrap();
    journal.bind_cas_root(cas_root).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            request.record().workspace_id().clone(),
            PlatformFileIdentityV1::new(b"linux-root-v1:cas-contract-fixture".to_vec()).unwrap(),
        ))
        .unwrap();
    seed_journal_to_prepared_effect(&mut journal, request, intent);
}

fn seed_journal_to_prepared_effect(
    journal: &mut SqliteRuntimeJournal,
    request: &PrepareMutationRequest,
    intent: &ToolIntent,
) {
    let binding = request.record().tool_intent();
    let turn_id = binding.turn_id().clone();
    let attempt_id = binding.attempt_id().clone();
    let tool_call_id = binding.tool_call_id().clone();
    let effect_id = binding.effect_id().clone();
    commit_action(
        journal,
        "seed-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: format!(
                "{} {}",
                request.record().operation().as_str(),
                request.record().relative_target().as_str()
            ),
        }],
    );
    commit_action(
        journal,
        "seed-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        "seed-proposal",
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(
                tool_call_id.clone(),
                "managed_workspace_write",
                request.record().canonical_intent_arguments(),
            )
            .unwrap(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        "seed-intent",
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
                "managed_workspace_write",
                request.record().canonical_intent_arguments(),
            )
            .unwrap(),
            intent: intent.clone(),
        }],
    );
    commit_action(
        journal,
        "seed-authorization",
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    let approval_id = id(
        &format!("{}-approval", tool_call_id.as_str()),
        ApprovalId::new,
    );
    commit_action(
        journal,
        "seed-approval-request",
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        "seed-approval-resolution",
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
        journal,
        "seed-effect-prepare",
        ReducerAction::PrepareToolEffect {
            attempt_id,
            tool_call_id,
            intent_digest: intent.digest().clone(),
            effect_id,
        },
        Vec::new(),
    );
    assert_eq!(journal.projection().revision(), SEED_REVISION);
}

fn parse_stage(value: &str) -> MutationPrepareStage {
    let role = |value| match value {
        "proposed" => BlobRole::Proposed,
        "backup" => BlobRole::Backup,
        other => panic!("unknown blob role {other}"),
    };
    let parts = value.split(':').collect::<Vec<_>>();
    match parts.as_slice() {
        ["cas", "file-synced", blob] => {
            MutationPrepareStage::Cas(CasPublishStage::TemporaryFileSynced(role(blob)))
        }
        ["cas", "published", blob] => {
            MutationPrepareStage::Cas(CasPublishStage::BlobAtomicallyPublished(role(blob)))
        }
        ["cas", "directory-synced", blob] => {
            MutationPrepareStage::Cas(CasPublishStage::BlobDirectorySynced(role(blob)))
        }
        ["db", "begin"] => MutationPrepareStage::DatabaseTransactionStarted,
        ["db", "before-commit"] => MutationPrepareStage::BeforeDatabaseCommit,
        ["db", "after-commit-before-ack"] => {
            MutationPrepareStage::AfterDatabaseCommitBeforeAcknowledge
        }
        _ => panic!("unknown mutation crash stage {value}"),
    }
}

fn persist_crash_marker(marker: &Path, stage: MutationPrepareStage) {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker)
        .unwrap();
    writeln!(file, "{stage:?}").unwrap();
    file.sync_all().unwrap();
    File::open(marker.parent().unwrap())
        .unwrap()
        .sync_all()
        .unwrap();
}

fn child_prepare(
    database: &Path,
    cas_root: &Path,
    marker: &Path,
    target: MutationPrepareStage,
) -> ! {
    let (request, _) = fixture_request();
    child_prepare_with_request(database, cas_root, marker, target, &request)
}

fn child_prepare_with_request(
    database: &Path,
    cas_root: &Path,
    marker: &Path,
    target: MutationPrepareStage,
    request: &PrepareMutationRequest,
) -> ! {
    let session_id = request.record().tool_intent().session_id().clone();
    let mut journal = SqliteRuntimeJournal::open(database, session_id).unwrap();
    let marker = marker.to_path_buf();
    let result = journal.prepare_managed_mutation_with_observer(
        cas_root,
        id("prepare-mutation-command", CommandId::new),
        SEED_REVISION,
        request,
        Some(&mut |stage| {
            if stage == target {
                persist_crash_marker(&marker, stage);
                std::process::exit(91);
            }
        }),
    );
    panic!("mutation crash observer did not terminate child: {result:?}");
}

#[test]
fn cas_mutation_crash_child() {
    let Ok(stage) = std::env::var(CHILD_STAGE_ENV) else {
        return;
    };
    let database = PathBuf::from(std::env::var_os(DATABASE_ENV).unwrap());
    let marker = PathBuf::from(std::env::var_os(MARKER_ENV).unwrap());
    child_prepare(
        &database,
        &PathBuf::from(std::env::var_os(CAS_ROOT_ENV).unwrap()),
        &marker,
        parse_stage(&stage),
    );
}

#[test]
fn move_cas_mutation_crash_child() {
    let Ok(stage) = std::env::var(CHILD_STAGE_ENV) else {
        return;
    };
    let database = PathBuf::from(std::env::var_os(DATABASE_ENV).unwrap());
    let cas_root = PathBuf::from(std::env::var_os(CAS_ROOT_ENV).unwrap());
    let marker = PathBuf::from(std::env::var_os(MARKER_ENV).unwrap());
    let (request, _) = fixture_move_request();
    child_prepare_with_request(&database, &cas_root, &marker, parse_stage(&stage), &request);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawCounts {
    commands: i64,
    mutations: i64,
    blobs: i64,
    references: i64,
    phases: i64,
    revision: i64,
}

fn raw_counts(database: &Path) -> RawCounts {
    let connection =
        Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let count = |table: &str| {
        connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    RawCounts {
        commands: count("runtime_commands"),
        mutations: count("managed_mutations"),
        blobs: count("cas_blobs"),
        references: count("mutation_blob_refs"),
        phases: count("managed_mutation_phases"),
        revision: connection
            .query_row("SELECT revision FROM runtime_projection", [], |row| {
                row.get(0)
            })
            .unwrap(),
    }
}

fn cas_entries(cas_root: &Path) -> Vec<String> {
    let mut entries = std::fs::read_dir(cas_root.join("objects"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

fn expected_startup_report(files: &[String], committed: bool) -> StartupRecoveryReport {
    let mut report = StartupRecoveryReport::default();
    if committed {
        let (request, _) = fixture_request();
        report.pending_mutations.push(PendingMutation {
            mutation_id: id("mutation-id", WorkspaceMutationId::new),
            workspace_id: request.record().workspace_id().clone(),
            relative_target: request.record().relative_target().clone(),
            move_destination: request.record().move_destination().cloned(),
            operation: request.record().operation(),
            status: ManagedMutationStatus::Prepared,
            settlement: None,
            root_binding: Some(WorkspaceRootBindingV1::new(
                request.record().workspace_id().clone(),
                PlatformFileIdentityV1::new(b"linux-root-v1:cas-contract-fixture".to_vec())
                    .unwrap(),
            )),
        });
    }
    for entry in files {
        if entry.starts_with(".pending-v1-") {
            report.pending_blobs.push(PendingBlob {
                entry_name: entry.clone(),
            });
        } else if !committed && matches!(entry.as_str(), PROPOSED_DIGEST | BACKUP_DIGEST) {
            report.orphan_blobs.push(OrphanBlob {
                digest_sha256: entry.clone(),
            });
        }
    }
    report
        .pending_mutations
        .sort_by(|left, right| left.mutation_id.as_str().cmp(right.mutation_id.as_str()));
    report.orphan_blobs.sort();
    report.pending_blobs.sort();
    report
}

fn run_crash(stage: &str) -> (TestDirectory, PathBuf, PathBuf) {
    let directory = TestDirectory::new(&stage.replace(':', "-"));
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    let marker = directory.path().join("stage-reached");
    create_seeded_store(&database, &cas_root);
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("cas_mutation_crash_child")
        .arg("--nocapture")
        .env(CHILD_STAGE_ENV, stage)
        .env(DATABASE_ENV, &database)
        .env(CAS_ROOT_ENV, &cas_root)
        .env(MARKER_ENV, &marker)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(91), "{stage}: {output:?}");
    assert!(marker.is_file(), "child exited before reaching {stage}");
    (directory, database, cas_root)
}

fn run_move_crash(stage: &str) -> (TestDirectory, PathBuf, PathBuf) {
    let directory = TestDirectory::new(&format!("move-{}", stage.replace(':', "-")));
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    let marker = directory.path().join("stage-reached");
    let (request, intent) = fixture_move_request();
    create_seeded_store_with_request(&database, &cas_root, &request, &intent);
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("move_cas_mutation_crash_child")
        .arg("--nocapture")
        .env(CHILD_STAGE_ENV, stage)
        .env(DATABASE_ENV, &database)
        .env(CAS_ROOT_ENV, &cas_root)
        .env(MARKER_ENV, &marker)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(91), "{stage}: {output:?}");
    assert!(marker.is_file(), "child exited before reaching {stage}");
    (directory, database, cas_root)
}

fn assert_committed_state(database: &Path, cas_root: &Path) {
    let (request, _) = fixture_request();
    assert_raw_prepared_state(database, &request);
    let counts = raw_counts(database);
    assert_eq!(counts.commands, 9);
    assert_eq!(counts.mutations, 1);
    assert_eq!(counts.blobs, 2);
    assert_eq!(counts.references, 2);
    assert_eq!(counts.phases, 1);
    assert_eq!(counts.revision, 9);
    for (digest, expected) in [
        (PROPOSED_DIGEST, PROPOSED_BYTES),
        (BACKUP_DIGEST, BACKUP_BYTES),
    ] {
        assert_eq!(
            std::fs::read(cas_root.join("objects").join(digest)).unwrap(),
            expected
        );
    }
    let (session_id, _, _, _, _, mutation_id) = fixture_ids();
    let journal = SqliteRuntimeJournal::open(database, session_id).unwrap();
    assert_eq!(journal.projection().revision(), Revision(9));
    assert_eq!(journal.projection().managed_mutations().len(), 1);
    assert_eq!(
        journal.projection().managed_mutations()[0].mutation_id(),
        &mutation_id
    );
    let report = journal.startup_recovery_report(cas_root).unwrap();
    assert_eq!(report.pending_mutations.len(), 1);
    assert!(report.orphan_blobs.is_empty());
}

fn assert_raw_prepared_state(database: &Path, request: &PrepareMutationRequest) {
    let connection =
        Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let command: (String, i64, i64, i64, i64) = connection
        .query_row(
            "SELECT command_id, base_revision, next_revision, event_count, ledger_count
             FROM runtime_commands WHERE session_id = 'mutation-session' AND next_revision = 9",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(command, ("prepare-mutation-command".to_owned(), 8, 9, 1, 0));
    assert_eq!(
        connection
            .query_row(
                "SELECT revision, last_event_sequence FROM runtime_projection
                 WHERE session_id = 'mutation-session'",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap(),
        (9, 9)
    );

    let event: (String, i64, i64, String, i64, i64, i64, String, String) = connection
        .query_row(
            "SELECT event_id, sequence, timestamp_milliseconds, timestamp_source,
                    public_event_schema_major, public_event_schema_minor, public_digest_input_version,
                    public_event_json, payload_json
             FROM execution_events
             WHERE session_id = 'mutation-session' AND command_id = 'prepare-mutation-command'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(event.0, "mutation-session:event:9");
    assert_eq!(event.1, 9);
    assert!(event.2 > 0);
    assert_eq!(event.3, "sqlite-runtime-journal");
    assert_eq!(
        (event.4, event.5, event.6),
        (
            i64::from(DURABLE_EVENT_SCHEMA_VERSION.major),
            i64::from(DURABLE_EVENT_SCHEMA_VERSION.minor),
            i64::from(CANONICAL_DIGEST_INPUT_VERSION_V1.0),
        )
    );
    let public: serde_json::Value = serde_json::from_str(&event.7).unwrap();
    assert_eq!(
        public,
        serde_json::json!({
            "kind": "WorkspaceMutationPrepared",
            "payload": {
                "mutation_id": "mutation-id",
                "effect_id": "mutation-effect"
            }
        })
    );
    let private: serde_json::Value = serde_json::from_str(&event.8).unwrap();
    let record = request.record();
    let (platform_identity, expected_content) = match record.expected_base() {
        ExpectedWorkspaceBaseV1::Existing { identity, content } => (identity.as_bytes(), content),
        ExpectedWorkspaceBaseV1::Absent => panic!("fixture must replace an existing file"),
    };
    let lower_hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let blob_json = |reference: &codepursuit_core::CasBlobReferenceV1| {
        serde_json::json!({
            "digest_sha256": reference.digest().to_lower_hex(),
            "size_bytes": reference.size_bytes(),
            "media_type": reference.media_type(),
            "sensitivity": "Workspace"
        })
    };
    assert_eq!(
        private,
        serde_json::json!({
            "kind": "WorkspaceMutationPrepared",
            "payload": {
                "record": {
                    "mutation_id": record.mutation_id().as_str(),
                    "workspace_id": record.workspace_id().as_str(),
                    "relative_target": record.relative_target().as_str(),
                    "move_destination": record.move_destination().map(|path| path.as_str()),
                    "operation": "Replace",
                    "expected_base": {
                        "kind": "Existing",
                        "payload": {
                            "platform_identity_hex": lower_hex(platform_identity),
                            "content": blob_json(expected_content)
                        }
                    },
                    "proposed": blob_json(record.proposed().unwrap()),
                    "backup": blob_json(record.backup().unwrap()),
                    "proposed_permissions": record.proposed_permissions(),
                    "tool_intent": {
                        "session_id": record.tool_intent().session_id().as_str(),
                        "turn_id": record.tool_intent().turn_id().as_str(),
                        "attempt_id": record.tool_intent().attempt_id().as_str(),
                        "tool_call_id": record.tool_intent().tool_call_id().as_str(),
                        "intent_digest": record.tool_intent().intent_digest().as_str(),
                        "effect_id": record.tool_intent().effect_id().as_str()
                    }
                }
            }
        })
    );

    connection
        .query_row(
            "SELECT prepared_command_id, workspace_id, relative_path_version,
                    relative_target, operation, expected_base_kind,
                    platform_identity_version, expected_platform_identity, expected_digest,
                    expected_size_bytes, proposed_digest, backup_digest, turn_id, attempt_id,
                    tool_call_id, intent_digest, effect_id, proposed_permissions
             FROM managed_mutations
             WHERE session_id = 'mutation-session' AND mutation_id = 'mutation-id'",
            [],
            |row| {
                assert_eq!(row.get::<_, String>(0)?, "prepare-mutation-command");
                assert_eq!(row.get::<_, String>(1)?, record.workspace_id().as_str());
                assert_eq!(row.get::<_, i64>(2)?, 1);
                assert_eq!(row.get::<_, String>(3)?, record.relative_target().as_str());
                assert_eq!(row.get::<_, String>(4)?, "replace");
                assert_eq!(row.get::<_, String>(5)?, "existing");
                assert_eq!(row.get::<_, i64>(6)?, 1);
                assert_eq!(row.get::<_, Vec<u8>>(7)?, platform_identity);
                assert_eq!(row.get::<_, String>(8)?, BACKUP_DIGEST);
                assert_eq!(row.get::<_, i64>(9)?, BACKUP_BYTES.len() as i64);
                assert_eq!(row.get::<_, String>(10)?, PROPOSED_DIGEST);
                assert_eq!(row.get::<_, String>(11)?, BACKUP_DIGEST);
                assert_eq!(row.get::<_, String>(12)?, "mutation-turn");
                assert_eq!(row.get::<_, String>(13)?, "mutation-attempt");
                assert_eq!(row.get::<_, String>(14)?, "mutation-tool-call");
                assert_eq!(
                    row.get::<_, String>(15)?,
                    record.tool_intent().intent_digest().as_str()
                );
                assert_eq!(row.get::<_, String>(16)?, "mutation-effect");
                assert_eq!(row.get::<_, Option<i64>>(17)?, None);
                Ok(())
            },
        )
        .unwrap();

    let references = connection
        .prepare(
            "SELECT role, digest_algorithm, digest, size_bytes, media_type, sensitivity
             FROM mutation_blob_refs
             WHERE session_id = 'mutation-session' AND mutation_id = 'mutation-id'
             ORDER BY role",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(references.len(), 2);
    for (role, algorithm, digest, size, media, sensitivity) in references {
        let (expected_digest, expected_size) = if role == "backup" {
            (BACKUP_DIGEST, BACKUP_BYTES.len() as i64)
        } else {
            assert_eq!(role, "proposed");
            (PROPOSED_DIGEST, PROPOSED_BYTES.len() as i64)
        };
        assert_eq!(algorithm, "sha256");
        assert_eq!(digest, expected_digest);
        assert_eq!(size, expected_size);
        assert_eq!(media, "text/plain");
        assert_eq!(sensitivity, "workspace");
    }
    let blobs = connection
        .prepare(
            "SELECT digest_algorithm, digest, size_bytes
             FROM cas_blobs ORDER BY digest",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        blobs,
        vec![
            (
                "sha256".to_owned(),
                BACKUP_DIGEST.to_owned(),
                BACKUP_BYTES.len() as i64,
            ),
            (
                "sha256".to_owned(),
                PROPOSED_DIGEST.to_owned(),
                PROPOSED_BYTES.len() as i64,
            ),
        ]
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT ordinal, phase, command_id, event_id FROM managed_mutation_phases",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap(),
        (
            1,
            "prepared".to_owned(),
            "prepare-mutation-command".to_owned(),
            "mutation-session:event:9".to_owned(),
        )
    );
}

#[test]
fn move_prepare_replays_both_paths_and_keeps_its_backup_reachable() {
    let (_directory, database, cas_root) = run_move_crash("db:after-commit-before-ack");
    let (request, _intent) = fixture_move_request();
    let session_id = request.record().tool_intent().session_id().clone();
    let workspace_id = request.record().workspace_id().clone();
    let root_identity =
        PlatformFileIdentityV1::new(b"linux-root-v1:cas-contract-fixture".to_vec()).unwrap();
    let before_reopen = raw_counts(&database);
    assert_eq!(before_reopen.commands, 9);
    assert_eq!(before_reopen.mutations, 1);
    assert_eq!(before_reopen.blobs, 1);
    assert_eq!(before_reopen.references, 1);
    assert_eq!(before_reopen.phases, 1);
    assert_eq!(before_reopen.revision, 9);

    let mut reopened = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let record = request.record();
    assert_eq!(
        reopened
            .projection()
            .managed_mutations()
            .iter()
            .find(|record| record.mutation_id() == request.record().mutation_id()),
        Some(record)
    );
    let stored = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT relative_target, move_destination, operation, expected_base_kind,
                    proposed_digest, proposed_permissions, backup_digest
             FROM managed_mutations WHERE session_id = 'mutation-session'
               AND mutation_id = 'mutation-id'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        stored,
        (
            "src/lib.rs".to_owned(),
            Some("src/module.rs".to_owned()),
            "move".to_owned(),
            "existing".to_owned(),
            None,
            None,
            Some(BACKUP_DIGEST.to_owned()),
        )
    );
    assert_eq!(
        reopened
            .read_cas_blob(&cas_root, record.backup().unwrap())
            .unwrap(),
        BACKUP_BYTES.to_vec()
    );
    let report = reopened.startup_recovery_report(&cas_root).unwrap();
    assert_eq!(
        report.pending_mutations,
        vec![PendingMutation {
            mutation_id: record.mutation_id().clone(),
            workspace_id,
            relative_target: record.relative_target().clone(),
            move_destination: record.move_destination().cloned(),
            operation: ManagedMutationOperation::Move,
            status: ManagedMutationStatus::Prepared,
            settlement: None,
            root_binding: Some(WorkspaceRootBindingV1::new(
                record.workspace_id().clone(),
                root_identity,
            )),
        }]
    );
    assert!(report.orphan_blobs.is_empty());
    assert_eq!(raw_counts(&database), before_reopen);

    let before_retry = (raw_counts(&database), cas_entries(&cas_root));
    assert!(matches!(
        reopened
            .prepare_managed_mutation(
                &cas_root,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &request,
            )
            .unwrap(),
        PrepareMutationOutcome::AlreadyPrepared(_)
    ));
    assert_eq!(
        (raw_counts(&database), cas_entries(&cas_root)),
        before_retry
    );
}

#[test]
fn mutation_targets_have_one_bounded_canonical_relative_representation() {
    assert_eq!(
        WorkspaceRelativePathV1::new("src/lib.rs").unwrap().as_str(),
        "src/lib.rs"
    );
    for invalid in [
        "",
        ".",
        "..",
        "/etc/passwd",
        "src//lib.rs",
        "src/./lib.rs",
        "src/../lib.rs",
        "src\\lib.rs",
    ] {
        assert!(
            WorkspaceRelativePathV1::new(invalid).is_err(),
            "{invalid:?} must not be accepted as a canonical relative target"
        );
    }
    let sensitive = MutationBlobInput::new(
        b"debug-canary-must-never-appear".to_vec(),
        "application/octet-stream",
        CasSensitivity::Sensitive,
    )
    .unwrap();
    let debug = format!("{sensitive:?}");
    assert!(!debug.contains("debug-canary-must-never-appear"));
    assert!(debug.contains("<redacted>"));
}

#[cfg(unix)]
#[test]
fn unsafe_or_swapped_cas_namespaces_never_gain_database_references() {
    let unsafe_directory = TestDirectory::new("unsafe-root");
    let unsafe_database = unsafe_directory.path().join("runtime.db");
    let unsafe_root = unsafe_directory.path().join("cas");
    std::fs::create_dir(&unsafe_root).unwrap();
    std::fs::set_permissions(&unsafe_root, std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut unsafe_journal =
        SqliteRuntimeJournal::create(&unsafe_database, id("unsafe-root-session", SessionId::new))
            .unwrap();
    assert!(matches!(
        unsafe_journal.bind_cas_root(&unsafe_root),
        Err(SqliteJournalError::Cas { .. })
    ));
    assert!(
        std::fs::read_dir(&unsafe_root).unwrap().next().is_none(),
        "an unsafe existing root must be rejected before marker creation"
    );
    assert_eq!(
        Connection::open(&unsafe_database)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM cas_store_binding", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0
    );

    let directory = TestDirectory::new("swapped-root");
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    let parked_root = directory.path().join("cas-parked");
    create_seeded_store(&database, &cas_root);
    let (request, _) = fixture_request();
    let (session_id, _, _, _, _, _) = fixture_ids();
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let result = journal.prepare_managed_mutation_with_observer(
        &cas_root,
        id("prepare-mutation-command", CommandId::new),
        SEED_REVISION,
        &request,
        Some(&mut |stage| {
            if stage == MutationPrepareStage::BeforeDatabaseCommit {
                std::fs::rename(&cas_root, &parked_root).unwrap();
                std::fs::create_dir(&cas_root).unwrap();
                std::fs::set_permissions(&cas_root, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
        }),
    );
    assert!(matches!(result, Err(SqliteJournalError::Cas { .. })));
    assert_eq!(raw_counts(&database).revision, 8);
    assert_eq!(raw_counts(&database).references, 0);
    assert!(std::fs::read_dir(&cas_root).unwrap().next().is_none());
    std::fs::remove_dir(&cas_root).unwrap();
    std::fs::rename(&parked_root, &cas_root).unwrap();

    let report = SqliteRuntimeJournal::open(&database, session_id.clone())
        .unwrap()
        .startup_recovery_report(&cas_root)
        .unwrap();
    assert_eq!(
        report
            .orphan_blobs
            .iter()
            .map(|blob| blob.digest_sha256.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([PROPOSED_DIGEST, BACKUP_DIGEST])
    );
    assert!(matches!(
        journal
            .prepare_managed_mutation(
                &cas_root,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &request,
            )
            .unwrap(),
        PrepareMutationOutcome::Prepared(_)
    ));

    std::fs::set_permissions(
        cas_root.join("objects"),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::open(&database, session_id)
            .unwrap()
            .startup_recovery_report(&cas_root),
        Err(SqliteJournalError::Cas { .. })
    ));
    std::fs::set_permissions(
        cas_root.join("objects"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
}

#[test]
fn storage_metadata_tampering_fails_closed_without_rewrite() {
    let layout_directory = TestDirectory::new("cas-layout-tamper");
    let layout_database = layout_directory.path().join("runtime.db");
    let layout_cas = layout_directory.path().join("cas");
    create_seeded_store(&layout_database, &layout_cas);
    let (layout_request, _) = fixture_request();
    let layout_binding = layout_request.record().tool_intent();
    Connection::open(&layout_database)
        .unwrap()
        .execute("UPDATE cas_store_binding SET layout_version = 2", [])
        .unwrap();
    let layout_counts = raw_counts(&layout_database);
    let layout_files = cas_entries(&layout_cas);
    assert!(matches!(
        SqliteRuntimeJournal::open(&layout_database, layout_binding.session_id().clone()),
        Err(SqliteJournalError::CasStoreIdentityMismatch)
    ));
    assert_eq!(raw_counts(&layout_database), layout_counts);
    assert_eq!(cas_entries(&layout_cas), layout_files);

    let binding_directory = TestDirectory::new("cas-binding-tamper");
    let binding_database = binding_directory.path().join("runtime.db");
    let binding_cas = binding_directory.path().join("cas");
    create_seeded_store(&binding_database, &binding_cas);
    let (binding_request, _) = fixture_request();
    let binding_identity = binding_request.record().tool_intent();
    let mut binding_handle =
        SqliteRuntimeJournal::open(&binding_database, binding_identity.session_id().clone())
            .unwrap();
    assert!(matches!(
        binding_handle
            .prepare_managed_mutation(
                &binding_cas,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &binding_request,
            )
            .unwrap(),
        PrepareMutationOutcome::Prepared(_)
    ));
    Connection::open(&binding_database)
        .unwrap()
        .execute(
            "UPDATE cas_store_binding SET store_id = ?1",
            ["0000000000000000000000000000000000000000000000000000000000000000"],
        )
        .unwrap();
    let binding_counts = raw_counts(&binding_database);
    let binding_files = cas_entries(&binding_cas);
    assert!(matches!(
        binding_handle.prepare_managed_mutation(
            &binding_cas,
            id("prepare-mutation-command", CommandId::new),
            SEED_REVISION,
            &binding_request,
        ),
        Err(SqliteJournalError::Cas { .. }) | Err(SqliteJournalError::CasStoreIdentityMismatch)
    ));
    assert_eq!(raw_counts(&binding_database), binding_counts);
    assert_eq!(cas_entries(&binding_cas), binding_files);
    assert_eq!(
        Connection::open(&binding_database)
            .unwrap()
            .query_row("SELECT store_id FROM cas_store_binding", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
        "0000000000000000000000000000000000000000000000000000000000000000"
    );

    let identity_directory = TestDirectory::new("storage-identity-tamper");
    let identity_database = identity_directory.path().join("runtime.db");
    let identity_cas = identity_directory.path().join("cas");
    create_seeded_store(&identity_database, &identity_cas);
    let (identity_request, _) = fixture_request();
    let identity_binding = identity_request.record().tool_intent();
    let mut identity_handle =
        SqliteRuntimeJournal::open(&identity_database, identity_binding.session_id().clone())
            .unwrap();
    let identity_before = (raw_counts(&identity_database), cas_entries(&identity_cas));
    Connection::open(&identity_database)
        .unwrap()
        .execute(
            "UPDATE storage_identity SET runtime_store_id = ?1",
            ["1111111111111111111111111111111111111111111111111111111111111111"],
        )
        .unwrap();
    assert!(matches!(
        identity_handle.prepare_managed_mutation(
            &identity_cas,
            id("identity-tamper-command", CommandId::new),
            SEED_REVISION,
            &identity_request,
        ),
        Err(SqliteJournalError::Cas { .. }) | Err(SqliteJournalError::CasStoreIdentityMismatch)
    ));
    assert_eq!(raw_counts(&identity_database), identity_before.0);
    assert_eq!(cas_entries(&identity_cas), identity_before.1);

    let directory = TestDirectory::new("ref-algorithm");
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    create_seeded_store(&database, &cas_root);
    let (request, _) = fixture_request();
    let binding = request.record().tool_intent();
    let mut journal = SqliteRuntimeJournal::open(&database, binding.session_id().clone()).unwrap();
    assert!(matches!(
        journal
            .prepare_managed_mutation(
                &cas_root,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &request,
            )
            .unwrap(),
        PrepareMutationOutcome::Prepared(_)
    ));
    drop(journal);
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             PRAGMA ignore_check_constraints = ON;",
        )
        .unwrap();
    connection
        .execute(
            "UPDATE mutation_blob_refs SET digest_algorithm = ?1",
            ["sha512"],
        )
        .unwrap();
    drop(connection);
    let before = raw_counts(&database);
    let files = cas_entries(&cas_root);
    let error = match SqliteRuntimeJournal::open(&database, binding.session_id().clone()) {
        Ok(_) => panic!("tampered reference algorithm must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        SqliteJournalError::MutationStateCorrupt { .. }
            | SqliteJournalError::CorruptDatabase { .. }
    ));
    assert_eq!(raw_counts(&database), before);
    assert_eq!(cas_entries(&cas_root), files);
    let observed = Connection::open(&database)
        .unwrap()
        .query_row(
            "SELECT digest_algorithm FROM mutation_blob_refs LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(observed, "sha512");
}

#[test]
fn representative_cas_and_database_boundaries_survive_process_death_and_exact_retry() {
    const STAGES: &[&str] = &[
        "cas:file-synced:proposed",
        "cas:published:proposed",
        "cas:directory-synced:backup",
        "db:before-commit",
        "db:after-commit-before-ack",
    ];

    for stage in STAGES {
        let (_directory, database, cas_root) = run_crash(stage);
        let committed = *stage == "db:after-commit-before-ack";
        let before_open = raw_counts(&database);
        assert_eq!(
            before_open.commands,
            if committed { 9 } else { 8 },
            "{stage}"
        );
        assert_eq!(before_open.mutations, i64::from(committed), "{stage}");
        assert_eq!(before_open.blobs, if committed { 2 } else { 0 }, "{stage}");
        assert_eq!(
            before_open.references,
            if committed { 2 } else { 0 },
            "{stage}"
        );
        assert_eq!(before_open.phases, i64::from(committed), "{stage}");
        assert_eq!(
            before_open.revision,
            if committed { 9 } else { 8 },
            "{stage}"
        );
        if committed {
            let (expected_request, _) = fixture_request();
            assert_raw_prepared_state(&database, &expected_request);
        }
        let files_before_open = cas_entries(&cas_root);

        let (session_id, _, _, _, _, _) = fixture_ids();
        let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        let first_report = reopened.startup_recovery_report(&cas_root).unwrap();
        assert_eq!(
            raw_counts(&database),
            before_open,
            "startup changed SQLite at {stage}"
        );
        assert_eq!(
            cas_entries(&cas_root),
            files_before_open,
            "startup changed CAS at {stage}"
        );
        assert_eq!(
            first_report,
            expected_startup_report(&files_before_open, committed),
            "{stage}"
        );

        let (request, _) = fixture_request();
        let mut retry_stages = Vec::new();
        let outcome = reopened
            .prepare_managed_mutation_with_observer(
                &cas_root,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &request,
                Some(&mut |observed| retry_stages.push(observed)),
            )
            .unwrap();
        assert_eq!(
            matches!(outcome, PrepareMutationOutcome::AlreadyPrepared(_)),
            committed,
            "{stage}"
        );
        assert_eq!(outcome.record(), request.record(), "{stage}");
        if committed {
            assert!(retry_stages.is_empty(), "exact retry mutated at {stage}");
        } else {
            let database_begin = retry_stages
                .iter()
                .position(|observed| *observed == MutationPrepareStage::DatabaseTransactionStarted)
                .expect("retry must enter the database transaction");
            for role in [BlobRole::Proposed, BlobRole::Backup] {
                let directory_sync = retry_stages
                    .iter()
                    .position(|observed| {
                        *observed
                            == MutationPrepareStage::Cas(CasPublishStage::BlobDirectorySynced(role))
                    })
                    .expect("retry must durably synchronize every referenced blob");
                assert!(
                    directory_sync < database_begin,
                    "{role:?} directory sync must precede SQLite begin after {stage}"
                );
            }
        }
        drop(reopened);
        assert_committed_state(&database, &cas_root);

        let (session_id, _, _, _, _, _) = fixture_ids();
        let mut second = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        let before_retry = (raw_counts(&database), cas_entries(&cas_root));
        assert!(matches!(
            second
                .prepare_managed_mutation(
                    &cas_root,
                    id("prepare-mutation-command", CommandId::new),
                    SEED_REVISION,
                    &request,
                )
                .unwrap(),
            PrepareMutationOutcome::AlreadyPrepared(_)
        ));
        assert_eq!(
            before_retry,
            (raw_counts(&database), cas_entries(&cas_root)),
            "{stage}"
        );
    }
}

#[test]
fn prepared_identity_conflicts_and_startup_scan_fail_closed_without_mutation() {
    let directory = TestDirectory::new("conflict-and-scan");
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    create_seeded_store(&database, &cas_root);
    let other_database = directory.path().join("other-runtime.db");
    let mut other = SqliteRuntimeJournal::create(
        &other_database,
        id("other-mutation-session", SessionId::new),
    )
    .unwrap();
    assert!(matches!(
        other.bind_cas_root(&cas_root),
        Err(SqliteJournalError::Cas { .. })
    ));
    drop(other);
    let wrong_root = directory.path().join("wrong-cas-root");
    let (session_id_for_root_check, _, _, _, _, _) = fixture_ids();
    let mut root_check = SqliteRuntimeJournal::open(&database, session_id_for_root_check).unwrap();
    assert!(matches!(
        root_check.bind_cas_root(&wrong_root),
        Err(SqliteJournalError::Cas { .. })
    ));
    assert!(!wrong_root.exists());
    drop(root_check);
    let (session_id, _, _, _, _, mutation_id) = fixture_ids();
    let (request, _) = fixture_request();
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let generic_reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: SEED_REVISION,
            action: ReducerAction::PrepareWorkspaceMutation {
                record: Box::new(request.record().clone()),
            },
        },
    )
    .unwrap();
    let before_generic_bypass = (raw_counts(&database), cas_entries(&cas_root));
    assert!(matches!(
        journal.commit(
            id("generic-mutation-command", CommandId::new),
            SEED_REVISION,
            generic_reduction,
            Vec::new(),
        ),
        Err(SqliteJournalError::ManagedMutationRequiresPrepareApi)
    ));
    assert_eq!(
        before_generic_bypass,
        (raw_counts(&database), cas_entries(&cas_root)),
        "the generic journal commit path must not bypass atomic CAS/entity prepare"
    );
    assert_eq!(journal.projection().revision(), SEED_REVISION);
    let unauthorized = PrepareMutationRequest::new(
        mutation_id.clone(),
        request.record().workspace_id().clone(),
        request.record().relative_target().clone(),
        request.record().operation(),
        request.record().expected_base().clone(),
        request.proposed().cloned(),
        request.backup().cloned(),
        ToolIntentBindingV1::new(
            request.record().tool_intent().session_id().clone(),
            request.record().tool_intent().turn_id().clone(),
            request.record().tool_intent().attempt_id().clone(),
            request.record().tool_intent().tool_call_id().clone(),
            IntentDigest::new("unapproved-different-intent").unwrap(),
            request.record().tool_intent().effect_id().clone(),
        ),
    )
    .unwrap();
    let before_rejection = (raw_counts(&database), cas_entries(&cas_root));
    assert!(matches!(
        journal.prepare_managed_mutation(
            &cas_root,
            id("unauthorized-mutation-command", CommandId::new),
            SEED_REVISION,
            &unauthorized,
        ),
        Err(SqliteJournalError::MutationPrecondition { .. })
    ));
    assert_eq!(
        before_rejection,
        (raw_counts(&database), cas_entries(&cas_root)),
        "rejected prepare must publish no CAS object"
    );
    let stale_reporter = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert!(matches!(
        journal
            .prepare_managed_mutation(
                &cas_root,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &request,
            )
            .unwrap(),
        PrepareMutationOutcome::Prepared(_)
    ));
    let refreshed_report = stale_reporter.startup_recovery_report(&cas_root).unwrap();
    assert_eq!(
        refreshed_report.pending_mutations,
        vec![codepursuit_storage::PendingMutation {
            mutation_id: mutation_id.clone(),
            workspace_id: request.record().workspace_id().clone(),
            relative_target: request.record().relative_target().clone(),
            move_destination: request.record().move_destination().cloned(),
            operation: request.record().operation(),
            status: ManagedMutationStatus::Prepared,
            settlement: None,
            root_binding: Some(WorkspaceRootBindingV1::new(
                request.record().workspace_id().clone(),
                PlatformFileIdentityV1::new(b"linux-root-v1:cas-contract-fixture".to_vec(),)
                    .unwrap(),
            )),
        }]
    );
    assert!(refreshed_report.orphan_blobs.is_empty());
    let baseline = (raw_counts(&database), cas_entries(&cas_root));

    let record = request.record();
    let binding = record.tool_intent();
    let changed_backup = MutationBlobInput::new(
        b"different expected base".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let conflicts = vec![
        PrepareMutationRequest::new(
            mutation_id.clone(),
            id("workspace-two", WorkspaceId::new),
            record.relative_target().clone(),
            record.operation(),
            record.expected_base().clone(),
            request.proposed().cloned(),
            request.backup().cloned(),
            binding.clone(),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            WorkspaceRelativePathV1::new("src/other.rs").unwrap(),
            record.operation(),
            record.expected_base().clone(),
            request.proposed().cloned(),
            request.backup().cloned(),
            binding.clone(),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            record.relative_target().clone(),
            record.operation(),
            ExpectedWorkspaceBaseV1::Existing {
                identity: PlatformFileIdentityV1::new(b"different-identity".to_vec()).unwrap(),
                content: request.backup().unwrap().reference(),
            },
            request.proposed().cloned(),
            request.backup().cloned(),
            binding.clone(),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            record.relative_target().clone(),
            record.operation(),
            ExpectedWorkspaceBaseV1::Existing {
                identity: PlatformFileIdentityV1::new(b"linux-statx-v1:fixture".to_vec()).unwrap(),
                content: changed_backup.reference(),
            },
            request.proposed().cloned(),
            Some(changed_backup),
            binding.clone(),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            record.relative_target().clone(),
            record.operation(),
            record.expected_base().clone(),
            Some(
                MutationBlobInput::new(
                    b"different proposed content".to_vec(),
                    "text/plain",
                    CasSensitivity::Workspace,
                )
                .unwrap(),
            ),
            request.backup().cloned(),
            binding.clone(),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            record.relative_target().clone(),
            record.operation(),
            record.expected_base().clone(),
            request.proposed().cloned(),
            request.backup().cloned(),
            ToolIntentBindingV1::new(
                binding.session_id().clone(),
                binding.turn_id().clone(),
                binding.attempt_id().clone(),
                id("different-tool-call", ToolCallId::new),
                binding.intent_digest().clone(),
                binding.effect_id().clone(),
            ),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            record.relative_target().clone(),
            record.operation(),
            record.expected_base().clone(),
            request.proposed().cloned(),
            request.backup().cloned(),
            ToolIntentBindingV1::new(
                binding.session_id().clone(),
                binding.turn_id().clone(),
                binding.attempt_id().clone(),
                binding.tool_call_id().clone(),
                IntentDigest::new("different-intent-digest").unwrap(),
                binding.effect_id().clone(),
            ),
        )
        .unwrap(),
        PrepareMutationRequest::new(
            mutation_id.clone(),
            record.workspace_id().clone(),
            record.relative_target().clone(),
            record.operation(),
            record.expected_base().clone(),
            request.proposed().cloned(),
            request.backup().cloned(),
            ToolIntentBindingV1::new(
                binding.session_id().clone(),
                binding.turn_id().clone(),
                binding.attempt_id().clone(),
                binding.tool_call_id().clone(),
                binding.intent_digest().clone(),
                id("different-effect", EffectId::new),
            ),
        )
        .unwrap(),
    ];
    for conflicting in conflicts {
        assert!(matches!(
            journal.prepare_managed_mutation(
                &cas_root,
                id("prepare-mutation-command", CommandId::new),
                SEED_REVISION,
                &conflicting,
            ),
            Err(SqliteJournalError::CommandIdConflict { .. })
        ));
        assert_eq!(baseline, (raw_counts(&database), cas_entries(&cas_root)));
    }
    assert!(matches!(
        journal.prepare_managed_mutation(
            &cas_root,
            id("different-command-same-mutation", CommandId::new),
            Revision(9),
            &request,
        ),
        Err(SqliteJournalError::MutationIdConflict { .. })
    ));
    assert_eq!(baseline, (raw_counts(&database), cas_entries(&cas_root)));

    let same_effect_different_mutation = PrepareMutationRequest::new(
        id("different-mutation-id", WorkspaceMutationId::new),
        request.record().workspace_id().clone(),
        request.record().relative_target().clone(),
        request.record().operation(),
        request.record().expected_base().clone(),
        request.proposed().cloned(),
        request.backup().cloned(),
        request.record().tool_intent().clone(),
    )
    .unwrap();
    assert!(matches!(
        journal.prepare_managed_mutation(
            &cas_root,
            id("different-mutation-command", CommandId::new),
            Revision(9),
            &same_effect_different_mutation,
        ),
        Err(SqliteJournalError::MutationEffectConflict { .. })
    ));
    assert_eq!(baseline, (raw_counts(&database), cas_entries(&cas_root)));

    let unknown = cas_root.join("objects").join("do-not-delete-unknown");
    std::fs::write(&unknown, b"unknown sentinel").unwrap();
    let malformed_pending = cas_root.join("objects").join(".pending-v1-not-valid");
    std::fs::write(&malformed_pending, b"not a CodePursuit pending object").unwrap();
    let corrupt_address = cas_root.join("objects").join("0".repeat(64));
    std::fs::write(&corrupt_address, b"content does not match its address").unwrap();
    #[cfg(unix)]
    let non_utf8 = cas_root
        .join("objects")
        .join(std::ffi::OsString::from_vec(vec![0xff, b'-', b'x']));
    #[cfg(unix)]
    std::fs::write(&non_utf8, b"opaque unknown entry").unwrap();
    File::open(cas_root.join("objects"))
        .unwrap()
        .sync_all()
        .unwrap();
    drop(journal);
    let first = SqliteRuntimeJournal::open(&database, session_id.clone())
        .unwrap()
        .startup_recovery_report(&cas_root)
        .unwrap();
    let second = SqliteRuntimeJournal::open(&database, session_id)
        .unwrap()
        .startup_recovery_report(&cas_root)
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(
        first.pending_mutations,
        vec![codepursuit_storage::PendingMutation {
            mutation_id,
            workspace_id: request.record().workspace_id().clone(),
            relative_target: request.record().relative_target().clone(),
            move_destination: request.record().move_destination().cloned(),
            operation: request.record().operation(),
            status: ManagedMutationStatus::Prepared,
            settlement: None,
            root_binding: Some(WorkspaceRootBindingV1::new(
                request.record().workspace_id().clone(),
                PlatformFileIdentityV1::new(b"linux-root-v1:cas-contract-fixture".to_vec(),)
                    .unwrap(),
            )),
        }]
    );
    let observed_unknown = first
        .unknown_entries
        .iter()
        .map(|entry| entry.entry_name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let mut expected_unknown = std::collections::BTreeSet::from([
        "utf8:.pending-v1-not-valid",
        "utf8:do-not-delete-unknown",
    ]);
    #[cfg(unix)]
    expected_unknown.insert("unix-bytes:ff2d78");
    assert_eq!(observed_unknown, expected_unknown);
    assert!(first.orphan_blobs.iter().any(|blob| {
        blob.digest_sha256 == "0000000000000000000000000000000000000000000000000000000000000000"
    }));
    assert_eq!(std::fs::read(unknown).unwrap(), b"unknown sentinel");
    assert_eq!(
        std::fs::read(malformed_pending).unwrap(),
        b"not a CodePursuit pending object"
    );
    assert_eq!(
        std::fs::read(corrupt_address).unwrap(),
        b"content does not match its address"
    );
    #[cfg(unix)]
    assert_eq!(std::fs::read(non_utf8).unwrap(), b"opaque unknown entry");

    let missing = cas_root.join("objects").join(PROPOSED_DIGEST);
    std::fs::remove_file(&missing).unwrap();
    File::open(cas_root.join("objects"))
        .unwrap()
        .sync_all()
        .unwrap();
    let dangling =
        SqliteRuntimeJournal::open(&database, id("mutation-session", SessionId::new)).unwrap();
    assert!(matches!(
        dangling.startup_recovery_report(&cas_root),
        Err(SqliteJournalError::MutationStateCorrupt { .. })
    ));
    assert!(
        !missing.exists(),
        "startup must not synthesize a missing blob"
    );
}

#[test]
fn startup_orphan_reachability_includes_every_runtime_session() {
    let directory = TestDirectory::new("global-session-reachability");
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    create_seeded_store(&database, &cas_root);

    let connection = Connection::open(&database).unwrap();
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .unwrap();
    connection
        .execute(
            "INSERT INTO runtime_sessions(session_id) VALUES ('mutation-session-two')",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO runtime_projection(session_id, revision, last_event_sequence)
             VALUES ('mutation-session-two', 0, 0)",
            [],
        )
        .unwrap();
    drop(connection);

    let (second_request, second_intent) = second_session_request();
    let mut second = SqliteRuntimeJournal::open(
        &database,
        second_request.record().tool_intent().session_id().clone(),
    )
    .unwrap();
    second.bind_cas_root(&cas_root).unwrap();
    second
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            second_request.record().workspace_id().clone(),
            PlatformFileIdentityV1::new(b"linux-root-v1:session-two-fixture".to_vec()).unwrap(),
        ))
        .unwrap();
    seed_journal_to_prepared_effect(&mut second, &second_request, &second_intent);
    assert!(matches!(
        second
            .prepare_managed_mutation(
                &cas_root,
                id("prepare-mutation-two", CommandId::new),
                SEED_REVISION,
                &second_request,
            )
            .unwrap(),
        PrepareMutationOutcome::Prepared(_)
    ));
    drop(second);

    let primary_report =
        SqliteRuntimeJournal::open(&database, id("mutation-session", SessionId::new))
            .unwrap()
            .startup_recovery_report(&cas_root)
            .unwrap();
    assert!(primary_report.pending_mutations.is_empty());
    assert!(
        primary_report.orphan_blobs.is_empty(),
        "a blob live in session two must not be an orphan while session one is open"
    );
    let second_report =
        SqliteRuntimeJournal::open(&database, id("mutation-session-two", SessionId::new))
            .unwrap()
            .startup_recovery_report(&cas_root)
            .unwrap();
    assert_eq!(
        second_report.pending_mutations,
        vec![PendingMutation {
            mutation_id: id("mutation-id-two", WorkspaceMutationId::new),
            workspace_id: second_request.record().workspace_id().clone(),
            relative_target: second_request.record().relative_target().clone(),
            move_destination: second_request.record().move_destination().cloned(),
            operation: second_request.record().operation(),
            status: ManagedMutationStatus::Prepared,
            settlement: None,
            root_binding: Some(WorkspaceRootBindingV1::new(
                second_request.record().workspace_id().clone(),
                PlatformFileIdentityV1::new(b"linux-root-v1:session-two-fixture".to_vec()).unwrap(),
            )),
        }]
    );
    assert!(second_report.orphan_blobs.is_empty());
}
