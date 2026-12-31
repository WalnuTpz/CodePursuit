use codepursuit::{
    ManagedWriteCommandIds, ManagedWriteOutcome, ManagedWriteRuntime, ManagedWriteStage,
    RewindCoverage, RewindState, backup_data, dry_run_rewind, restore_data, rewind_or_recover,
};
use codepursuit_core::{
    AccountProfileIdentity, AuthorizationDecision, CasSensitivity, EffectRecovery,
    ExpectedWorkspaceBaseV1, JournalCommit, MANAGED_MUTATION_OPERATION_NAME_V1,
    ManagedMutationConflictReason, ManagedMutationOperation, ManagedMutationSettlement,
    ManagedMutationStatus, PlannedEffect, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
    ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint, ReducerAction,
    ReducerCommand, SemanticLedgerEntry, ToolIntent, ToolIntentBindingV1, ToolPrincipal,
    ToolPrincipalKind, ToolProposal, WorkspaceRelativePathV1, reduce,
};
use codepursuit_platform::{ManagedWorkspace, WorkspaceWriteStage};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CheckpointId, CommandId, EffectId, ModelAttemptId, SessionId,
    ToolCallId, TurnId, WorkspaceId, WorkspaceMutationId,
};
use codepursuit_storage::{
    MutationBlobInput, PrepareMutationRequest, SessionCollaborationMode, SessionDescriptor,
    SqliteRuntimeJournal,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m4-rewind-{}-{}",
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
        "{\"temperature\":0}",
    )
    .unwrap()
}

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(id(command, CommandId::new), revision, reduction, ledger)
            .unwrap(),
        JournalCommit::Committed
    );
}

fn commands(name: &impl Fn(&str) -> String) -> ManagedWriteCommandIds {
    ManagedWriteCommandIds::new(
        id(&name("effect-start-command"), CommandId::new),
        id(&name("mutation-applied-command"), CommandId::new),
        id(&name("mutation-finalized-command"), CommandId::new),
        id(&name("mutation-settlement-command"), CommandId::new),
        id(&name("effect-outcome-command"), CommandId::new),
        id(&name("tool-outcome-command"), CommandId::new),
        id(&name("turn-terminal-command"), CommandId::new),
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_replace(
    journal: &mut SqliteRuntimeJournal,
    cas: &PathBuf,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    path: &str,
    current: &[u8],
    replacement: &[u8],
    name: impl Fn(&str) -> String,
) {
    execute_mutation(
        journal,
        cas,
        workspace,
        session_id,
        turn_id,
        attempt_id,
        path,
        ManagedMutationOperation::Replace,
        current,
        Some(replacement),
        None,
        None,
        name,
    );
}

#[allow(clippy::too_many_arguments)]
fn execute_delete(
    journal: &mut SqliteRuntimeJournal,
    cas: &PathBuf,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    path: &str,
    current: &[u8],
    name: impl Fn(&str) -> String,
) {
    execute_mutation(
        journal,
        cas,
        workspace,
        session_id,
        turn_id,
        attempt_id,
        path,
        ManagedMutationOperation::Delete,
        current,
        None,
        None,
        None,
        name,
    );
}

#[allow(clippy::too_many_arguments)]
fn execute_replace_with_permissions(
    journal: &mut SqliteRuntimeJournal,
    cas: &PathBuf,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    path: &str,
    current: &[u8],
    replacement: &[u8],
    permissions: u32,
    name: impl Fn(&str) -> String,
) {
    execute_mutation(
        journal,
        cas,
        workspace,
        session_id,
        turn_id,
        attempt_id,
        path,
        ManagedMutationOperation::Replace,
        current,
        Some(replacement),
        Some(permissions),
        None,
        name,
    );
}

#[allow(clippy::too_many_arguments)]
fn execute_mutation(
    journal: &mut SqliteRuntimeJournal,
    cas: &PathBuf,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    path: &str,
    operation: ManagedMutationOperation,
    current: &[u8],
    replacement: Option<&[u8]>,
    permissions: Option<u32>,
    crash_at: Option<ManagedWriteStage>,
    name: impl Fn(&str) -> String,
) {
    let tool_call_id = id(&name("call"), ToolCallId::new);
    let effect_id = id(&name("effect"), EffectId::new);
    let mutation_id = id(&name("mutation"), WorkspaceMutationId::new);
    let relative = WorkspaceRelativePathV1::new(path).unwrap();
    let expected = workspace.inspect_expected_base(&relative).unwrap();
    let proposed = replacement.map(|replacement| {
        MutationBlobInput::new(
            replacement.to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap()
    });
    let backup = match (&expected, operation) {
        (ExpectedWorkspaceBaseV1::Existing { content, .. }, _) => Some(
            MutationBlobInput::new(
                current.to_vec(),
                content.media_type(),
                content.sensitivity(),
            )
            .unwrap(),
        ),
        (ExpectedWorkspaceBaseV1::Absent, ManagedMutationOperation::Create) => None,
        (ExpectedWorkspaceBaseV1::Absent, _) => panic!("fixture target must exist"),
    };
    let binding = |digest| {
        ToolIntentBindingV1::new(
            session_id.clone(),
            turn_id.clone(),
            attempt_id.clone(),
            tool_call_id.clone(),
            digest,
            effect_id.clone(),
        )
    };
    let provisional = PrepareMutationRequest::new(
        mutation_id.clone(),
        workspace.binding().workspace_id().clone(),
        relative.clone(),
        operation,
        expected.clone(),
        proposed.clone(),
        backup.clone(),
        binding(codepursuit_core::IntentDigest::new("placeholder").unwrap()),
    )
    .unwrap();
    let provisional = with_test_permissions(provisional, permissions);
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            if journal.lineage().is_some() {
                codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID
            } else {
                "managed-write"
            },
            workspace.binding().workspace_id().clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec![format!(
            "workspace:{}",
            workspace.binding().workspace_id().as_str()
        )],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = PrepareMutationRequest::new(
        mutation_id.clone(),
        workspace.binding().workspace_id().clone(),
        relative,
        operation,
        expected,
        proposed,
        backup,
        binding(intent.digest().clone()),
    )
    .unwrap();
    let request = with_test_permissions(request, permissions);

    commit_action(
        journal,
        &name("proposal-command"),
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(
                tool_call_id.clone(),
                MANAGED_MUTATION_OPERATION_NAME_V1,
                intent.normalized_arguments(),
            )
            .unwrap(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &name("intent-command"),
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
                MANAGED_MUTATION_OPERATION_NAME_V1,
                intent.normalized_arguments(),
            )
            .unwrap(),
            intent: intent.clone(),
        }],
    );
    commit_action(
        journal,
        &name("authorization-command"),
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    let approval_id = id(&name("approval"), ApprovalId::new);
    commit_action(
        journal,
        &name("approval-request-command"),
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
        &name("approval-resolve-command"),
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
        vec![SemanticLedgerEntry::ApprovalResolved {
            turn_id: turn_id.clone(),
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
        &name("effect-prepare-command"),
        ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id,
            intent_digest: intent.digest().clone(),
            effect_id,
        },
        Vec::new(),
    );
    journal
        .prepare_managed_mutation(
            cas,
            id(&name("prepare-mutation-command"), CommandId::new),
            journal.projection().revision(),
            &request,
        )
        .unwrap();
    if let Some(crash_at) = crash_at {
        let mut observer = |stage| {
            if stage == crash_at {
                panic!("simulated process interruption at {stage:?}");
            }
        };
        ManagedWriteRuntime::execute_or_recover(
            journal,
            cas,
            workspace,
            &mutation_id,
            &commands(&name),
            Some(&mut observer),
        )
        .unwrap();
    } else {
        ManagedWriteRuntime::execute_or_recover(
            journal,
            cas,
            workspace,
            &mutation_id,
            &commands(&name),
            None,
        )
        .unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_move(
    journal: &mut SqliteRuntimeJournal,
    cas: &PathBuf,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    source: &str,
    destination: &str,
    current: &[u8],
    crash_at: Option<ManagedWriteStage>,
    name: impl Fn(&str) -> String,
) {
    let _ = execute_move_with_before_execute(
        journal,
        cas,
        workspace,
        session_id,
        turn_id,
        attempt_id,
        source,
        destination,
        current,
        || {},
        crash_at,
        name,
    );
}

#[allow(clippy::too_many_arguments)]
fn execute_move_with_before_execute(
    journal: &mut SqliteRuntimeJournal,
    cas: &PathBuf,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    source: &str,
    destination: &str,
    current: &[u8],
    before_execute: impl FnOnce(),
    crash_at: Option<ManagedWriteStage>,
    name: impl Fn(&str) -> String,
) -> (ManagedWriteOutcome, Vec<ManagedWriteStage>) {
    let tool_call_id = id(&name("call"), ToolCallId::new);
    let effect_id = id(&name("effect"), EffectId::new);
    let mutation_id = id(&name("mutation"), WorkspaceMutationId::new);
    let source = WorkspaceRelativePathV1::new(source).unwrap();
    let destination = WorkspaceRelativePathV1::new(destination).unwrap();
    let expected = workspace.inspect_expected_base(&source).unwrap();
    let backup = match &expected {
        ExpectedWorkspaceBaseV1::Existing { content, .. } => MutationBlobInput::new(
            current.to_vec(),
            content.media_type(),
            content.sensitivity(),
        )
        .unwrap(),
        ExpectedWorkspaceBaseV1::Absent => panic!("fixture Move source must exist"),
    };
    assert_eq!(
        workspace.inspect_expected_base(&destination).unwrap(),
        ExpectedWorkspaceBaseV1::Absent,
        "fixture Move destination must be absent"
    );
    let binding = |digest| {
        ToolIntentBindingV1::new(
            session_id.clone(),
            turn_id.clone(),
            attempt_id.clone(),
            tool_call_id.clone(),
            digest,
            effect_id.clone(),
        )
    };
    let provisional = PrepareMutationRequest::new_move(
        mutation_id.clone(),
        workspace.binding().workspace_id().clone(),
        source.clone(),
        destination.clone(),
        expected.clone(),
        backup.clone(),
        binding(codepursuit_core::IntentDigest::new("placeholder").unwrap()),
    )
    .unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "managed-write",
            workspace.binding().workspace_id().clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec![
            format!("workspace:{}:managed-move-source", source.as_str()),
            format!(
                "workspace:{}:managed-move-destination",
                destination.as_str()
            ),
        ],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = PrepareMutationRequest::new_move(
        mutation_id.clone(),
        workspace.binding().workspace_id().clone(),
        source,
        destination,
        expected,
        backup,
        binding(intent.digest().clone()),
    )
    .unwrap();
    let proposal = ToolProposal::new(
        tool_call_id.clone(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        intent.normalized_arguments(),
    )
    .unwrap();
    commit_action(
        journal,
        &name("proposal-command"),
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &name("intent-command"),
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal,
            intent: intent.clone(),
        }],
    );
    commit_action(
        journal,
        &name("authorization-command"),
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    let approval_id = id(&name("approval"), ApprovalId::new);
    commit_action(
        journal,
        &name("approval-request-command"),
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
        &name("approval-resolve-command"),
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
        vec![SemanticLedgerEntry::ApprovalResolved {
            turn_id: turn_id.clone(),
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
        &name("effect-prepare-command"),
        ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id,
            intent_digest: intent.digest().clone(),
            effect_id,
        },
        Vec::new(),
    );
    journal
        .prepare_managed_mutation(
            cas,
            id(&name("prepare-mutation-command"), CommandId::new),
            journal.projection().revision(),
            &request,
        )
        .unwrap();
    before_execute();
    let mut stages = Vec::new();
    let mut observer = |stage| {
        stages.push(stage);
        if crash_at == Some(stage) {
            panic!("simulated process interruption at {stage:?}");
        }
    };
    let outcome = ManagedWriteRuntime::execute_or_recover(
        journal,
        cas,
        workspace,
        &mutation_id,
        &commands(&name),
        Some(&mut observer as &mut dyn FnMut(ManagedWriteStage)),
    )
    .unwrap();
    (outcome, stages)
}

fn with_test_permissions(
    request: PrepareMutationRequest,
    permissions: Option<u32>,
) -> PrepareMutationRequest {
    match permissions {
        Some(permissions) => request.with_proposed_permissions(permissions).unwrap(),
        None => request,
    }
}

struct RewindFixture {
    database: PathBuf,
    cas: PathBuf,
    workspace: ManagedWorkspace,
    parent: SqliteRuntimeJournal,
    parent_id: SessionId,
    checkpoint_id: CheckpointId,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
}

fn started_rewind_fixture(
    directory: &TestDirectory,
    workspace_root: &PathBuf,
    prefix: &str,
) -> RewindFixture {
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("runtime.db.cas");
    let parent_id = id(&format!("{prefix}-parent"), SessionId::new);
    let checkpoint_id = id(&format!("{prefix}-checkpoint"), CheckpointId::new);
    let workspace = ManagedWorkspace::open(
        workspace_root,
        id(&format!("{prefix}-workspace"), WorkspaceId::new),
    )
    .unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    let product_descriptor = SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("openai").unwrap(),
            ProviderEndpointV1::new("https://provider.invalid", "/v1", "rewind-destination").unwrap(),
            AccountProfileIdentity::profile("rewind-profile").unwrap(),
            ProviderApiSurfaceV1::new("responses", "2026-08-24").unwrap(),
            ProviderModelIdentity::new("rewind-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("rewind-transport").unwrap(),
        ),
        r#"{"schema_version":2,"builtin_policy":"coding","instruction_policy":"disabled","builtin_tool_schema_version":1,"builtin_toolset_version":10}"#,
    ).unwrap();
    parent.bind_session_descriptor(&product_descriptor).unwrap();
    parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();
    let turn_id = id(&format!("{prefix}-turn"), TurnId::new);
    let attempt_id = id(&format!("{prefix}-attempt"), ModelAttemptId::new);
    commit_action(
        &mut parent,
        &format!("{prefix}-start-turn"),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: format!("test {prefix}"),
        }],
    );
    commit_action(
        &mut parent,
        &format!("{prefix}-start-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    RewindFixture {
        database,
        cas,
        workspace,
        parent,
        parent_id,
        checkpoint_id,
        turn_id,
        attempt_id,
    }
}

fn rewind_history_fixture(directory: &TestDirectory) -> (RewindFixture, PathBuf) {
    let root = directory.0.join("workspace");
    fs::create_dir(&root).unwrap();
    let target = root.join("file.txt");
    fs::write(&target, b"A").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    (started_rewind_fixture(directory, &root, "history"), target)
}

impl RewindFixture {
    fn cli(&self, root: &Path, options: &[&str]) -> std::process::Output {
        let config = self.database.with_file_name("config.json");
        fs::write(
            &config,
            serde_json::to_vec(&json!({
                "schema_version": 2,
                "database_path": self.database,
                "workspace_root": root,
                "session_id": self.parent_id,
                "workspace_id": self.workspace.binding().workspace_id(),
                "provider": {
                    "kind": "openai",
                    "origin": "https://provider.invalid",
                    "base_path": "/v1",
                    "destination_fingerprint": "rewind-destination",
                    "account_profile": "rewind-profile",
                    "api_revision": "2026-08-24",
                    "model": "rewind-model",
                    "transport_options_fingerprint": "rewind-transport",
                    "credential_env": "CODEPURSUIT_UNUSED_REWIND_CREDENTIAL"
                },
                "builtin_policy": "coding",
                "approval_policy": "deny",
                "instruction_policy": "disabled",
                "egress": { "expires_at_unix_ms": u64::MAX }
            }))
            .unwrap(),
        )
        .unwrap();
        std::process::Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .args(["rewind", "--config"])
            .arg(config)
            .args(["--to", self.checkpoint_id.as_str(), self.parent_id.as_str()])
            .args(options)
            .output()
            .unwrap()
    }

    fn replace(&mut self, path: &str, current: &[u8], replacement: &[u8], step: &str) {
        execute_replace(
            &mut self.parent,
            &self.cas,
            &self.workspace,
            &self.parent_id,
            &self.turn_id,
            &self.attempt_id,
            path,
            current,
            replacement,
            |kind| format!("history-{step}-{kind}"),
        );
    }

    fn move_file(&mut self, source: &str, destination: &str, current: &[u8]) {
        execute_move(
            &mut self.parent,
            &self.cas,
            &self.workspace,
            &self.parent_id,
            &self.turn_id,
            &self.attempt_id,
            source,
            destination,
            current,
            None,
            |kind| format!("history-move-{kind}"),
        );
    }

    fn rewind_after_reopen(
        self,
    ) -> (
        codepursuit::RewindPlan,
        Result<codepursuit::RewindOutcome, codepursuit::RewindError>,
    ) {
        drop(self.parent);
        let parent = SqliteRuntimeJournal::open(&self.database, self.parent_id).unwrap();
        let plan =
            dry_run_rewind(&parent, &self.checkpoint_id, &self.cas, &[&self.workspace]).unwrap();
        let result = rewind_or_recover(
            &self.database,
            &parent,
            &self.checkpoint_id,
            id("history-child", SessionId::new),
            &self.cas,
            &[&self.workspace],
        );
        (plan, result)
    }

    fn assert_rewind_blocked(self, target: &Path, expected: &[u8]) {
        assert_eq!(fs::read(target).unwrap(), expected);
        let database = self.database.clone();
        let (plan, result) = self.rewind_after_reopen();
        assert_eq!(
            fs::read(target).unwrap(),
            expected,
            "can_apply = {}, result = {result:?}",
            plan.can_apply()
        );
        assert!(
            !plan.can_apply(),
            "preview allowed a rewind across a manual change"
        );
        assert!(
            matches!(plan.blockers(), [codepursuit::RewindBlocker::InterveningChange { path, .. }]
            if path == target.file_name().unwrap().to_str().unwrap()),
            "{:?}",
            plan.blockers()
        );
        assert!(matches!(
            result,
            Err(codepursuit::RewindError::Blocked(blockers)) if blockers == plan.blockers()
        ));
        assert_eq!(
            SqliteRuntimeJournal::list_sessions(&database)
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn rewind_history_continuous_replacements_restore_checkpoint() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    fixture.replace("file.txt", b"A", b"B", "first");
    fixture.replace("file.txt", b"B", b"D", "second");
    assert_eq!(fs::read(&target).unwrap(), b"D");

    let (plan, result) = fixture.rewind_after_reopen();
    assert!(plan.can_apply(), "{:?}", plan.blockers());
    assert_eq!(result.unwrap().state(), RewindState::Completed);
    assert_eq!(fs::read(&target).unwrap(), b"A");
}

#[test]
fn rewind_history_blocks_manual_edit_after_reopen() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    fixture.replace("file.txt", b"A", b"B", "first");
    fs::write(&target, b"C").unwrap();
    fixture.replace("file.txt", b"C", b"C+D", "second");

    fixture.assert_rewind_blocked(&target, b"C+D");
}

#[test]
fn rewind_history_cli_copies_only_the_intervening_version() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    let root = target.parent().unwrap();
    fixture.replace("file.txt", b"A", b"B", "first");
    fs::write(&target, b"C").unwrap();
    for args in [vec!["init", "-q"], vec!["add", "-f", "--", "file.txt"]] {
        assert!(
            std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let index = fs::read(root.join(".git/index")).unwrap();
    fixture.replace("file.txt", b"C", b"C+D", "$BASH_VERSION");
    let goals = codepursuit_storage::SessionGoalStore::open(&fixture.database).unwrap();
    let goal = goals
        .set(&fixture.parent_id, "retain my edits", None)
        .unwrap();
    let preview = fixture.cli(root, &[]);
    println!(
        "{}{}",
        String::from_utf8_lossy(&preview.stdout),
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(preview.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&preview.stdout).contains("--copy-before"));
    let output = fixture.cli(root, &["--apply", "--json"]);
    assert_eq!(output.status.code(), Some(4));
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["schema_version"], 4);
    assert_eq!(plan["managed_coverage"], "blocked");
    let blocker = &plan["blockers"][0];
    assert_eq!(blocker["kind"], "intervening_change");
    assert_ne!(blocker["previous_result"], blocker["next_base"]);
    let token = blocker["copy_before"].as_str().unwrap();
    let copy = fixture.cli(root, &["--copy-before", token]);
    assert!(
        copy.status.success(),
        "{}",
        String::from_utf8_lossy(&copy.stderr)
    );
    assert_eq!(copy.stdout, b"C");
    let other = fixture.cli(root, &["--copy-before", "history-first-mutation"]);
    assert_eq!(other.status.code(), Some(4));
    assert!(other.stdout.is_empty());
    assert_eq!(goals.get(&fixture.parent_id).unwrap(), Some(goal));
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("$BASH_VERSION"));
    assert_eq!(fs::read(&target).unwrap(), b"C+D");
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&fixture.database)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn rewind_history_blocks_manual_chmod() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    fixture.replace("file.txt", b"A", b"B", "first");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.replace("file.txt", b"B", b"D", "second");

    fixture.assert_rewind_blocked(&target, b"D");
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
}

#[test]
fn rewind_history_blocks_manual_removal_before_managed_create() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    fixture.replace("file.txt", b"A", b"B", "first");
    fs::remove_file(&target).unwrap();
    execute_mutation(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "file.txt",
        ManagedMutationOperation::Create,
        b"",
        Some(b"D"),
        None,
        None,
        |kind| format!("history-create-{kind}"),
    );

    fixture.assert_rewind_blocked(&target, b"D");
}

#[test]
fn rewind_history_blocks_manual_recreation_after_managed_delete() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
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
    assert!(!target.exists());
    fs::write(&target, b"C").unwrap();
    fixture.replace("file.txt", b"C", b"C+D", "second");

    fixture.assert_rewind_blocked(&target, b"C+D");
}

#[test]
fn rewind_history_blocks_manual_edit_at_move_destination() {
    let directory = TestDirectory::new();
    let (mut fixture, source) = rewind_history_fixture(&directory);
    let destination = source.with_file_name("moved.txt");
    fixture.move_file("file.txt", "moved.txt", b"A");
    fs::write(&destination, b"C").unwrap();
    fixture.replace("moved.txt", b"C", b"C+D", "second");

    fixture.assert_rewind_blocked(&destination, b"C+D");
    assert!(!source.exists());
}

#[test]
fn rewind_history_blocks_manual_removal_before_move_to_same_path() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    let source = target.with_file_name("other.txt");
    fs::write(&source, b"other").unwrap();
    fixture.replace("file.txt", b"A", b"B", "first");
    fs::remove_file(&target).unwrap();
    fixture.move_file("other.txt", "file.txt", b"other");

    fixture.assert_rewind_blocked(&target, b"other");
    assert!(!source.exists());
}

#[test]
fn rewind_history_blocks_manual_edit_with_unrelated_move() {
    let directory = TestDirectory::new();
    let (mut fixture, target) = rewind_history_fixture(&directory);
    let source = target.with_file_name("other.txt");
    let destination = target.with_file_name("moved.txt");
    fs::write(&source, b"other").unwrap();
    fixture.replace("file.txt", b"A", b"B", "first");
    fs::write(&target, b"C").unwrap();
    fixture.move_file("other.txt", "moved.txt", b"other");
    fixture.replace("file.txt", b"C", b"C+D", "second");

    fixture.assert_rewind_blocked(&target, b"C+D");
    assert!(!source.exists());
    assert_eq!(fs::read(destination).unwrap(), b"other");
}

#[test]
fn deleted_executable_rewinds_with_its_original_permissions_after_reopen() {
    let directory = TestDirectory::new();
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("cas");
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
    let script = workspace_root.join("run.sh");
    fs::write(&script, b"#!/bin/sh\necho original\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let parent_id = id("rewind-delete-parent", SessionId::new);
    let child_id = id("rewind-delete-child", SessionId::new);
    let checkpoint_id = id("rewind-delete-checkpoint", CheckpointId::new);
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        id("rewind-delete-workspace", WorkspaceId::new),
    )
    .unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();

    let turn_id = id("rewind-delete-turn", TurnId::new);
    let attempt_id = id("rewind-delete-attempt", ModelAttemptId::new);
    commit_action(
        &mut parent,
        "rewind-delete-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "delete the script".to_owned(),
        }],
    );
    commit_action(
        &mut parent,
        "rewind-delete-start-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    let contents = b"#!/bin/sh\necho original\n";
    execute_delete(
        &mut parent,
        &cas,
        &workspace,
        &parent_id,
        &turn_id,
        &attempt_id,
        "run.sh",
        contents,
        |kind| format!("rewind-delete-{kind}"),
    );
    assert!(!script.exists());

    let outcome = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(fs::read(&script).unwrap(), contents);
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );

    let child = SqliteRuntimeJournal::open(&database, child_id).unwrap();
    assert_eq!(child.projection().managed_mutations().len(), 1);
    assert_eq!(
        child.projection().managed_mutations()[0].proposed_permissions(),
        Some(0o755)
    );
}

#[test]
fn mode_only_rewind_detects_chmod_drift_and_restores_the_checkpoint_mode() {
    let directory = TestDirectory::new();
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("cas");
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
    let target = workspace_root.join("script.sh");
    let contents = b"#!/bin/sh\necho stable\n";
    fs::write(&target, contents).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

    let parent_id = id("rewind-mode-drift-parent", SessionId::new);
    let child_id = id("rewind-mode-drift-child", SessionId::new);
    let checkpoint_id = id("rewind-mode-drift-checkpoint", CheckpointId::new);
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        id("rewind-mode-drift-workspace", WorkspaceId::new),
    )
    .unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();

    let turn_id = id("rewind-mode-drift-turn", TurnId::new);
    let attempt_id = id("rewind-mode-drift-attempt", ModelAttemptId::new);
    commit_action(
        &mut parent,
        "rewind-mode-drift-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "change the script mode".to_owned(),
        }],
    );
    commit_action(
        &mut parent,
        "rewind-mode-drift-start-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    execute_replace_with_permissions(
        &mut parent,
        &cas,
        &workspace,
        &parent_id,
        &turn_id,
        &attempt_id,
        "script.sh",
        contents,
        contents,
        0o755,
        |kind| format!("rewind-mode-drift-{kind}"),
    );
    assert_eq!(fs::read(&target).unwrap(), contents);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o755
    );
    drop(parent);

    let parent = SqliteRuntimeJournal::open(&database, parent_id).unwrap();
    assert_eq!(
        parent.projection().managed_mutations()[0].proposed_permissions(),
        Some(0o755)
    );
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let drift = dry_run_rewind(&parent, &checkpoint_id, &cas, &[&workspace]).unwrap();
    assert!(!drift.can_apply());
    assert!(matches!(
        drift.blockers().first(),
        Some(codepursuit::RewindBlocker::WorkspaceDrift { path, .. }) if path == "script.sh"
    ));
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();

    let plan = dry_run_rewind(&parent, &checkpoint_id, &cas, &[&workspace]).unwrap();
    assert!(plan.can_apply(), "{:?}", plan.blockers());
    assert_eq!(plan.changes().len(), 1);
    assert_eq!(
        plan.changes()[0].operation(),
        ManagedMutationOperation::Replace
    );
    let outcome = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(fs::read(&target).unwrap(), contents);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o644
    );

    let child = SqliteRuntimeJournal::open(&database, child_id).unwrap();
    assert_eq!(
        child.projection().managed_mutations()[0].proposed_permissions(),
        Some(0o644)
    );
}

#[test]
fn explicit_mode_survives_journal_reopen_across_publish_recovery() {
    for (case, crash_at) in [
        (
            "pre-publish",
            ManagedWriteStage::Filesystem(WorkspaceWriteStage::StagingFileSynced),
        ),
        (
            "post-publish",
            ManagedWriteStage::Filesystem(WorkspaceWriteStage::TargetAtomicallyPublished),
        ),
    ] {
        let directory = TestDirectory::new();
        let database = directory.0.join("runtime.db");
        let cas = directory.0.join("cas");
        let workspace_root = directory.0.join("workspace");
        fs::create_dir(&workspace_root).unwrap();
        fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
        let target = workspace_root.join("script.sh");
        fs::write(&target, b"old contents\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        let session_id = id(&format!("mode-recovery-{case}-session"), SessionId::new);
        let workspace = ManagedWorkspace::open(
            &workspace_root,
            id(&format!("mode-recovery-{case}-workspace"), WorkspaceId::new),
        )
        .unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
        journal.bind_cas_root(&cas).unwrap();
        journal.bind_workspace_root(workspace.binding()).unwrap();
        journal.bind_session_descriptor(&descriptor()).unwrap();

        let turn_id = id(&format!("mode-recovery-{case}-turn"), TurnId::new);
        let attempt_id = id(
            &format!("mode-recovery-{case}-attempt"),
            ModelAttemptId::new,
        );
        commit_action(
            &mut journal,
            &format!("mode-recovery-{case}-start-turn"),
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                attachments: Vec::new(),
                turn_id: turn_id.clone(),
                source: codepursuit_core::TurnInputSource::User,
                input: "replace and recover the script".to_owned(),
            }],
        );
        commit_action(
            &mut journal,
            &format!("mode-recovery-{case}-start-attempt"),
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
            Vec::new(),
        );

        let name = |kind: &str| format!("mode-recovery-{case}-{kind}");
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_mutation(
                &mut journal,
                &cas,
                &workspace,
                &session_id,
                &turn_id,
                &attempt_id,
                "script.sh",
                ManagedMutationOperation::Replace,
                b"old contents\n",
                Some(b"new contents\n"),
                Some(0o751),
                Some(crash_at),
                name,
            );
        }));
        assert!(crashed.is_err());

        let mutation_id = id(&name("mutation"), WorkspaceMutationId::new);
        drop(journal);
        let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
        assert_eq!(
            journal.projection().managed_mutations()[0].proposed_permissions(),
            Some(0o751)
        );
        let outcome = ManagedWriteRuntime::execute_or_recover(
            &mut journal,
            &cas,
            &workspace,
            &mutation_id,
            &commands(&name),
            None,
        )
        .unwrap();
        assert!(matches!(
            outcome,
            codepursuit::ManagedWriteOutcome::Finalized(_)
        ));
        assert_eq!(fs::read(&target).unwrap(), b"new contents\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o751
        );

        drop(journal);
        let journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        assert_eq!(
            journal.projection().managed_mutations()[0].proposed_permissions(),
            Some(0o751)
        );
    }
}

#[test]
fn managed_replace_rewinds_into_a_durable_child_branch() {
    let directory = TestDirectory::new();
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("cas");
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
    let first_target = workspace_root.join("a.txt");
    let second_target = workspace_root.join("b.txt");
    fs::write(&first_target, b"first-before").unwrap();
    fs::write(&second_target, b"second-before").unwrap();

    let parent_id = id("m4-parent", SessionId::new);
    let child_id = id("m4-child", SessionId::new);
    let workspace =
        ManagedWorkspace::open(&workspace_root, id("m4-workspace", WorkspaceId::new)).unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    let checkpoint_id = id("m4-checkpoint", CheckpointId::new);
    parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();

    let turn_id = id("m4-parent-turn", TurnId::new);
    let attempt_id = id("m4-parent-attempt", ModelAttemptId::new);
    commit_action(
        &mut parent,
        "m4-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "replace two targets".to_owned(),
        }],
    );
    commit_action(
        &mut parent,
        "m4-start-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    execute_replace(
        &mut parent,
        &cas,
        &workspace,
        &parent_id,
        &turn_id,
        &attempt_id,
        "a.txt",
        b"first-before",
        b"first-after",
        |kind| format!("m4-parent-a-{kind}"),
    );
    execute_replace(
        &mut parent,
        &cas,
        &workspace,
        &parent_id,
        &turn_id,
        &attempt_id,
        "b.txt",
        b"second-before",
        b"second-after",
        |kind| format!("m4-parent-b-{kind}"),
    );
    assert_eq!(fs::read(&first_target).unwrap(), b"first-after");
    assert_eq!(fs::read(&second_target).unwrap(), b"second-after");

    fs::write(&first_target, b"external drift").unwrap();
    let drift = dry_run_rewind(&parent, &checkpoint_id, &cas, &[&workspace]).unwrap();
    assert!(!drift.can_apply());
    assert_eq!(drift.blockers().len(), 1);
    assert_eq!(fs::read(&first_target).unwrap(), b"external drift");
    assert_eq!(fs::read(&second_target).unwrap(), b"second-after");
    fs::write(&first_target, b"first-after").unwrap();

    let plan = dry_run_rewind(&parent, &checkpoint_id, &cas, &[&workspace]).unwrap();
    assert!(plan.can_apply(), "{:?}", plan.blockers());
    assert_eq!(plan.changes().len(), 2);
    assert_eq!(plan.coverage(), RewindCoverage::Full);

    let mut child = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        checkpoint_id.clone(),
        child_id.clone(),
    )
    .unwrap();
    let child_turn = id("m4-child:rewind:turn", TurnId::new);
    let child_attempt = id("m4-child:rewind:attempt", ModelAttemptId::new);
    commit_action(
        &mut child,
        "m4-child:rewind:start-turn",
        ReducerAction::StartTurn {
            turn_id: child_turn.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: child_turn.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "rewind to checkpoint m4-checkpoint".to_owned(),
        }],
    );
    commit_action(
        &mut child,
        "m4-child:rewind:start-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: child_attempt.clone(),
        },
        Vec::new(),
    );
    execute_replace(
        &mut child,
        &cas,
        &workspace,
        &child_id,
        &child_turn,
        &child_attempt,
        "a.txt",
        b"first-after",
        b"first-before",
        |kind| format!("m4-child:rewind:{kind}:0"),
    );
    drop(child);
    assert_eq!(fs::read(&first_target).unwrap(), b"first-before");
    assert_eq!(fs::read(&second_target).unwrap(), b"second-after");

    let outcome = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(fs::read(&first_target).unwrap(), b"first-before");
    assert_eq!(fs::read(&second_target).unwrap(), b"second-before");
    let parent_revision = parent.projection().revision();

    let repeated = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(repeated.state(), RewindState::Completed);
    assert_eq!(parent.projection().revision(), parent_revision);
    let child = SqliteRuntimeJournal::open(&database, child_id).unwrap();
    assert_eq!(child.projection().managed_mutations().len(), 2);
    assert!(
        child
            .projection()
            .current_turn()
            .unwrap()
            .terminal()
            .is_some()
    );
}

#[test]
fn rewind_child_inherits_current_mode_and_retry_keeps_the_existing_child_mode() {
    let directory = TestDirectory::new();
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("cas");
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let parent_id = id("rewind-mode-parent", SessionId::new);
    let child_id = id("rewind-mode-child", SessionId::new);
    let checkpoint_id = id("rewind-mode-checkpoint", CheckpointId::new);
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        id("rewind-mode-workspace", WorkspaceId::new),
    )
    .unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();

    parent
        .update_collaboration_mode(SessionCollaborationMode::Plan)
        .unwrap();
    let outcome = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    let child = SqliteRuntimeJournal::open(&database, child_id.clone()).unwrap();
    assert_eq!(
        child.session_descriptor().unwrap().collaboration_mode(),
        SessionCollaborationMode::Plan
    );
    drop(child);

    parent
        .update_collaboration_mode(SessionCollaborationMode::Build)
        .unwrap();
    let repeated = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(repeated.state(), RewindState::Completed);
    let child = SqliteRuntimeJournal::open(&database, child_id).unwrap();
    assert_eq!(
        child.session_descriptor().unwrap().collaboration_mode(),
        SessionCollaborationMode::Plan
    );
}

#[test]
fn a_restored_local_rewind_is_context_not_a_fabricated_model_tool_call() {
    let directory = TestDirectory::new();
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("runtime.db.cas");
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::write(workspace_root.join("file.txt"), b"before").unwrap();
    let parent_id = id("rewind-context-parent", SessionId::new);
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        id("rewind-context-workspace", WorkspaceId::new),
    )
    .unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    let checkpoint_id = id("before-the-edit", CheckpointId::new);
    parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();
    let turn_id = id("edit-turn", TurnId::new);
    let attempt_id = id("edit-attempt", ModelAttemptId::new);
    commit_action(
        &mut parent,
        "edit-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "edit file.txt".to_owned(),
        }],
    );
    commit_action(
        &mut parent,
        "edit-attempt-start",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    execute_replace(
        &mut parent,
        &cas,
        &workspace,
        &parent_id,
        &turn_id,
        &attempt_id,
        "file.txt",
        b"before",
        b"after",
        |kind| format!("edit-{kind}"),
    );

    drop(parent);
    let config_path = directory.0.join("source-config.json");
    fs::write(
        &config_path,
        serde_json::to_vec(&json!({
            "schema_version": 2,
            "database_path": database,
            "workspace_root": workspace_root,
            "session_id": parent_id,
            "workspace_id": workspace.binding().workspace_id(),
            "provider": {
                "kind": "openai",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "rewind-backup-destination",
                "api_revision": "2026-08-24",
                "model": "rewind-backup-model",
                "transport_options_fingerprint": "rewind-backup-transport",
                "credential_env": "CODEPURSUIT_UNUSED_REWIND_BACKUP_CREDENTIAL"
            },
            "builtin_policy": "coding",
            "approval_policy": "deny",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        }))
        .unwrap(),
    )
    .unwrap();
    let backup = directory.0.join("native-backup");
    let backup_report = backup_data(&config_path, &backup).unwrap();
    assert_eq!(backup_report.databases, 1);
    assert_eq!(backup_report.sessions, 1);

    let restored_root = directory.0.join("native-restore");
    let restore_report = restore_data(&backup, &restored_root).unwrap();
    assert_eq!(
        restore_report.config_path,
        restored_root.join("config.json")
    );
    let restored_database = restored_root.join("data/runtime.db");
    let restored_cas = restored_root.join("data/runtime.db.cas");
    let restored_parent =
        SqliteRuntimeJournal::open(&restored_database, parent_id.clone()).unwrap();
    let plan = dry_run_rewind(
        &restored_parent,
        &checkpoint_id,
        &restored_cas,
        &[&workspace],
    )
    .unwrap();
    assert!(plan.can_apply(), "{:?}", plan.blockers());

    let child_id = id("rewind-context-child", SessionId::new);
    let outcome = rewind_or_recover(
        &restored_database,
        &restored_parent,
        &checkpoint_id,
        child_id.clone(),
        &restored_cas,
        &[&workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(
        fs::read(workspace_root.join("file.txt")).unwrap(),
        b"before"
    );

    drop(restored_parent);
    let child = SqliteRuntimeJournal::open(&restored_database, child_id).unwrap();
    let context = codepursuit_core::ContextCompiler::default()
        .compile(child.projection().context_epoch(), child.ledger())
        .unwrap();
    assert!(
        context.fragments().iter().all(|fragment| !matches!(
            fragment.content(),
            codepursuit_core::ContextFragmentContent::ToolCall { .. }
                | codepursuit_core::ContextFragmentContent::ToolOutcome { .. }
        )),
        "a local rewind is not a Provider-originated tool call"
    );
    assert!(context.fragments().iter().any(|fragment| matches!(fragment.content(),
        codepursuit_core::ContextFragmentContent::Text(text) if text.to_lowercase().contains("applied")
    )), "the model must still see the actual local rewind outcome");
    assert_eq!(child.projection().managed_mutations().len(), 1);
}

#[test]
fn move_destination_appearing_after_prepare_conflicts_before_platform_apply() {
    let directory = TestDirectory::new();
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let source = workspace_root.join("source.txt");
    let destination = workspace_root.join("destination.txt");
    fs::write(&source, b"original move source\n").unwrap();
    let source_inode = fs::metadata(&source).unwrap().ino();
    let mut fixture = started_rewind_fixture(&directory, &workspace_root, "move-effect-boundary");
    let mutation_id = id("move-effect-boundary-mutation", WorkspaceMutationId::new);
    let mut destination_inode = None;

    let (outcome, stages) = execute_move_with_before_execute(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "source.txt",
        "destination.txt",
        b"original move source\n",
        || {
            fs::write(&destination, b"external destination occupant\n").unwrap();
            destination_inode = Some(fs::metadata(&destination).unwrap().ino());
        },
        None,
        |kind| format!("move-effect-boundary-{kind}"),
    );

    assert!(matches!(
        outcome,
        ManagedWriteOutcome::Conflict {
            reason: ManagedMutationConflictReason::ExpectedBaseChanged,
            ..
        }
    ));
    assert!(stages.contains(&ManagedWriteStage::EffectStartDurable));
    assert!(stages.contains(&ManagedWriteStage::MutationConflictDurable));
    assert!(
        stages
            .iter()
            .all(|stage| !matches!(stage, ManagedWriteStage::Filesystem(_))),
        "a stale Move must settle before calling platform apply: {stages:?}"
    );
    assert_eq!(
        fixture
            .parent
            .projection()
            .managed_mutation_status(&mutation_id),
        Some(ManagedMutationStatus::Conflict)
    );
    assert_eq!(
        fixture
            .parent
            .projection()
            .managed_mutation_settlement(&mutation_id),
        Some(ManagedMutationSettlement::Conflict(
            ManagedMutationConflictReason::ExpectedBaseChanged
        ))
    );
    assert_eq!(fs::read(&source).unwrap(), b"original move source\n");
    assert_eq!(fs::metadata(&source).unwrap().ino(), source_inode);
    assert_eq!(
        fs::read(&destination).unwrap(),
        b"external destination occupant\n"
    );
    assert_eq!(
        fs::metadata(&destination).unwrap().ino(),
        destination_inode.unwrap()
    );
}

#[test]
fn rewind_reverses_move_edit_move_delete_chain_and_counts_unique_paths() {
    let directory = TestDirectory::new();
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
    let source = workspace_root.join("a.txt");
    fs::write(&source, b"before\n").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o751)).unwrap();
    let mut fixture = started_rewind_fixture(&directory, &workspace_root, "move-chain");

    execute_move(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "a.txt",
        "b.txt",
        b"before\n",
        None,
        |kind| format!("move-chain-first-{kind}"),
    );
    execute_replace(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "b.txt",
        b"before\n",
        b"after\n",
        |kind| format!("move-chain-edit-{kind}"),
    );
    execute_move(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "b.txt",
        "c.txt",
        b"after\n",
        None,
        |kind| format!("move-chain-second-{kind}"),
    );
    execute_delete(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "c.txt",
        b"after\n",
        |kind| format!("move-chain-delete-{kind}"),
    );
    assert!(!source.exists());
    assert!(!workspace_root.join("b.txt").exists());
    assert!(!workspace_root.join("c.txt").exists());

    let plan = dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert!(plan.can_apply(), "{:?}", plan.blockers());
    assert_eq!(plan.changes().len(), 4);
    assert_eq!(
        plan.changes()[0].operation(),
        ManagedMutationOperation::Create
    );
    assert_eq!(plan.changes()[1].path(), "c.txt");
    assert_eq!(plan.changes()[1].destination(), Some("b.txt"));
    assert_eq!(plan.changes()[3].path(), "b.txt");
    assert_eq!(plan.changes()[3].destination(), Some("a.txt"));

    let outcome = rewind_or_recover(
        &fixture.database,
        &fixture.parent,
        &fixture.checkpoint_id,
        id("move-chain-child", SessionId::new),
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(outcome.managed_paths(), 3);
    assert_eq!(fs::read(&source).unwrap(), b"before\n");
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        0o751
    );
    assert!(!workspace_root.join("b.txt").exists());
    assert!(!workspace_root.join("c.txt").exists());
}

#[test]
fn move_chain_path_reuse_detects_endpoint_drift_and_preserves_inode() {
    let directory = TestDirectory::new();
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let source = workspace_root.join("a.txt");
    let reused = workspace_root.join("b.txt");
    fs::write(&source, b"same inode\n").unwrap();
    let original_inode = fs::metadata(&source).unwrap().ino();
    let mut fixture = started_rewind_fixture(&directory, &workspace_root, "move-reuse");

    execute_move(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "a.txt",
        "b.txt",
        b"same inode\n",
        None,
        |kind| format!("move-reuse-first-{kind}"),
    );
    execute_move(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "b.txt",
        "a.txt",
        b"same inode\n",
        None,
        |kind| format!("move-reuse-second-{kind}"),
    );
    assert_eq!(fs::metadata(&source).unwrap().ino(), original_inode);
    assert!(!reused.exists());

    let plan = dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert!(plan.can_apply(), "{:?}", plan.blockers());
    assert_eq!(plan.changes().len(), 2);
    fs::write(&reused, b"external occupant").unwrap();
    let drift = dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert!(!drift.can_apply());
    assert!(
        drift
            .blockers()
            .contains(&codepursuit::RewindBlocker::WorkspaceDrift {
                workspace_id: fixture.workspace.binding().workspace_id().clone(),
                path: "b.txt".to_owned(),
            })
    );
    assert_eq!(fs::read(&reused).unwrap(), b"external occupant");
    fs::remove_file(&reused).unwrap();

    let outcome = rewind_or_recover(
        &fixture.database,
        &fixture.parent,
        &fixture.checkpoint_id,
        id("move-reuse-child", SessionId::new),
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(outcome.managed_paths(), 2);
    assert_eq!(fs::metadata(&source).unwrap().ino(), original_inode);
    assert_eq!(fs::read(&source).unwrap(), b"same inode\n");
    assert!(!reused.exists());
}

#[test]
fn interrupted_inverse_move_is_reconciled_from_the_persisted_child_record() {
    let directory = TestDirectory::new();
    let workspace_root = directory.0.join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let source = workspace_root.join("a.txt");
    let destination = workspace_root.join("b.txt");
    fs::write(&source, b"durable move\n").unwrap();
    let original_inode = fs::metadata(&source).unwrap().ino();
    let mut fixture = started_rewind_fixture(&directory, &workspace_root, "move-recovery");

    execute_move(
        &mut fixture.parent,
        &fixture.cas,
        &fixture.workspace,
        &fixture.parent_id,
        &fixture.turn_id,
        &fixture.attempt_id,
        "a.txt",
        "b.txt",
        b"durable move\n",
        None,
        |kind| format!("move-recovery-parent-{kind}"),
    );
    let child_id = dry_run_rewind(
        &fixture.parent,
        &fixture.checkpoint_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap()
    .child_session_id()
    .clone();
    let (mut child, child_turn, child_attempt) =
        recovery::start_child(&fixture.database, &fixture.checkpoint_id, &child_id);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute_move(
            &mut child,
            &fixture.cas,
            &fixture.workspace,
            &child_id,
            &child_turn,
            &child_attempt,
            "b.txt",
            "a.txt",
            b"durable move\n",
            Some(ManagedWriteStage::Filesystem(
                WorkspaceWriteStage::TargetAtomicallyPublished,
            )),
            |kind| format!("{}:rewind:{kind}:0", child_id.as_str()),
        );
    }));
    assert!(crashed.is_err());
    assert_eq!(fs::read(&source).unwrap(), b"durable move\n");
    assert!(!destination.exists());
    drop(child);

    let preview = fixture.cli(&workspace_root, &["--json"]);
    assert!(preview.status.success(), "{preview:?}");
    let plan: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(plan["existing_child_session_id"], child_id.as_str());
    assert_eq!(plan["changes"][0]["operation"], "move");
    assert_eq!(plan["changes"][0]["requires_reconciliation"], true);
    let recovered = rewind_or_recover(
        &fixture.database,
        &fixture.parent,
        &fixture.checkpoint_id,
        child_id.clone(),
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert_eq!(recovered.state(), RewindState::Completed);
    assert_eq!(recovered.managed_paths(), 2);
    assert_eq!(fs::read(&source).unwrap(), b"durable move\n");
    assert_eq!(fs::metadata(&source).unwrap().ino(), original_inode);
    assert!(!destination.exists());
    fs::write(&source, b"manual edit after recovery").unwrap();
    let repeated = rewind_or_recover(
        &fixture.database,
        &fixture.parent,
        &fixture.checkpoint_id,
        child_id,
        &fixture.cas,
        &[&fixture.workspace],
    )
    .unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"manual edit after recovery");
    assert_eq!(repeated.state(), RewindState::Completed);
}

#[test]
fn rewind_recovers_durable_inverse_across_linked_roots_and_qualifies_paths() {
    let directory = TestDirectory::new();
    let database = directory.0.join("runtime.db");
    let cas = directory.0.join("cas");
    let primary_root = directory.0.join("primary");
    let linked_root = directory.0.join("linked");
    fs::create_dir(&primary_root).unwrap();
    fs::create_dir(&linked_root).unwrap();
    let primary_target = primary_root.join("same.txt");
    let linked_target = linked_root.join("same.txt");
    fs::write(&primary_target, b"primary-before").unwrap();
    fs::write(&linked_target, b"linked-before").unwrap();

    let parent_id = id("multiroot-parent", SessionId::new);
    let checkpoint_id = id("multiroot-checkpoint", CheckpointId::new);
    let primary = ManagedWorkspace::open(&primary_root, id("z-primary", WorkspaceId::new)).unwrap();
    let linked = ManagedWorkspace::open(&linked_root, id("a-linked", WorkspaceId::new)).unwrap();
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id.clone()).unwrap();
    parent.bind_cas_root(&cas).unwrap();
    // Bind primary first to make sure checkpoint ordering is not primary selection.
    parent.bind_workspace_root(primary.binding()).unwrap();
    parent.bind_workspace_root(linked.binding()).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    let checkpoint = parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();
    assert_eq!(
        checkpoint
            .workspaces()
            .iter()
            .map(|binding| binding.workspace_id().as_str())
            .collect::<Vec<_>>(),
        ["a-linked", "z-primary"]
    );

    let turn_id = id("multiroot-turn", TurnId::new);
    let attempt_id = id("multiroot-attempt", ModelAttemptId::new);
    commit_action(
        &mut parent,
        "multiroot-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "change the same relative path in both roots".to_owned(),
        }],
    );
    commit_action(
        &mut parent,
        "multiroot-start-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    execute_replace(
        &mut parent,
        &cas,
        &primary,
        &parent_id,
        &turn_id,
        &attempt_id,
        "same.txt",
        b"primary-before",
        b"primary-after",
        |kind| format!("multiroot-parent-primary-{kind}"),
    );
    execute_replace(
        &mut parent,
        &cas,
        &linked,
        &parent_id,
        &turn_id,
        &attempt_id,
        "same.txt",
        b"linked-before",
        b"linked-after",
        |kind| format!("multiroot-parent-linked-{kind}"),
    );

    assert!(matches!(
        dry_run_rewind(&parent, &checkpoint_id, &cas, &[&primary]),
        Err(codepursuit::RewindError::Workspace(
            codepursuit_platform::WorkspaceFsError::WorkspaceBindingMismatch
        ))
    ));
    let plan = dry_run_rewind(&parent, &checkpoint_id, &cas, &[&primary, &linked]).unwrap();
    assert!(plan.can_apply(), "{:?}", plan.blockers());
    assert_eq!(plan.changes().len(), 2);
    assert_eq!(
        plan.changes()
            .iter()
            .map(|change| (change.workspace_id().as_str(), change.path()))
            .collect::<Vec<_>>(),
        [("a-linked", "same.txt"), ("z-primary", "same.txt")]
    );
    fs::write(&linked_target, b"external drift").unwrap();
    let drift = dry_run_rewind(&parent, &checkpoint_id, &cas, &[&primary, &linked]).unwrap();
    assert!(!drift.can_apply());
    assert!(
        drift
            .blockers()
            .contains(&codepursuit::RewindBlocker::WorkspaceDrift {
                workspace_id: linked.binding().workspace_id().clone(),
                path: "same.txt".to_owned(),
            })
    );
    fs::write(&linked_target, b"linked-after").unwrap();

    let child_id = plan.child_session_id().clone();
    let (mut child, child_turn_id, child_attempt_id) =
        recovery::start_child(&database, &checkpoint_id, &child_id);
    // The linked root sorts first, so this durably completes rewind mutation 0.
    execute_replace(
        &mut child,
        &cas,
        &linked,
        &child_id,
        &child_turn_id,
        &child_attempt_id,
        "same.txt",
        b"linked-after",
        b"linked-before",
        |kind| format!("{}:rewind:{kind}:0", child_id.as_str()),
    );
    drop(child);
    assert_eq!(fs::read(&linked_target).unwrap(), b"linked-before");
    assert_eq!(fs::read(&primary_target).unwrap(), b"primary-after");

    let resumed = codepursuit::RewindPlan::for_session(
        &database,
        &parent,
        &checkpoint_id,
        &cas,
        &[&primary, &linked],
    )
    .unwrap();
    assert_eq!(resumed.existing_child_session_id(), Some(&child_id));
    assert!(resumed.can_apply(), "{:?}", resumed.blockers());
    assert_eq!(
        resumed.completed_paths()[0].workspace_id(),
        linked.binding().workspace_id()
    );
    assert_eq!(resumed.changes().len(), 1);
    assert_eq!(
        resumed.changes()[0].workspace_id(),
        primary.binding().workspace_id()
    );
    assert_ne!(resumed.preview_id(), plan.preview_id());
    let outcome = rewind_or_recover(
        &database,
        &parent,
        &checkpoint_id,
        child_id.clone(),
        &cas,
        &[&primary, &linked],
    )
    .unwrap();
    assert_eq!(outcome.state(), RewindState::Completed);
    assert_eq!(outcome.managed_paths(), 2);
    assert!(outcome.unresolved_paths().is_empty());
    assert_eq!(outcome.completed_paths().len(), 2);
    assert_eq!(
        outcome
            .completed_paths()
            .iter()
            .map(|path| (path.workspace_id().as_str(), path.path()))
            .collect::<Vec<_>>(),
        [("a-linked", "same.txt"), ("z-primary", "same.txt")]
    );
    assert_eq!(fs::read(&primary_target).unwrap(), b"primary-before");
    assert_eq!(fs::read(&linked_target).unwrap(), b"linked-before");
}

#[path = "m4_checkpoint_rewind/recovery.rs"]
mod recovery;

#[path = "m4_checkpoint_rewind/interruption.rs"]
mod interruption;
#[path = "m4_checkpoint_rewind/move_review.rs"]
mod move_review;
