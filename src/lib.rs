//! CodePursuit composition-root behavior.

mod background;
mod backup;
mod changes;
mod child_data;
mod cli;
mod coding_child;
mod coding_tasks;
mod coding_workspace;
mod config_change;
mod config_file;
mod data_directory;
mod data_usage;
mod doctor;
mod export;
mod git_diff;
mod goal_command;
mod headless;
mod history;
mod hooks;
mod input;
mod instruction_exclusions;
mod interface;
mod lsp;
pub(crate) mod managed_preview;
mod mcp;
mod mcp_auth;
mod model_settings;
mod owner;
mod permission;
mod plan_implementation;
mod preview;
mod product;
mod product_tools;
mod provider_probe;
mod research;
mod research_child;
pub(crate) mod response_language;
mod review;
mod rewind;
mod session;
mod session_catalog;
mod session_delete;
mod session_picker;
pub mod skill_import;
mod skill_template;
mod skills;
mod source_link;
mod task_wait;
mod terminal_text;
mod tool_output;
mod tools;
mod tui;
mod usage;
mod usage_report;
mod view;
mod web_fetch;

pub use backup::{
    DataBackupError, DataBackupReport, RestoreProject, backup_data, restore_data,
    restore_project_copy,
};
pub use changes::{
    ChangeFile, ChangeListing, ChangePatch, ChangeScope, CodingHistory, ManagedHistoryEntry,
    RecordedBackgroundVerification, RecordedVerification, RecordedVerificationEdit,
    RecordedVerificationFile, RecordedVerificationFileBaseline, VerificationFileComparison,
    VerificationFileComparisonEntry, VerificationFileObservation, VerificationFileVersionRelation,
    compare_verification_files, list_workspace_changes, managed_mutation_history,
    read_workspace_change, recorded_verifications, write_managed_history,
};
pub use cli::{
    CliInvocation, CliOptions, LocalConfigDisplay, RunInputFailure, serve_cli,
    serve_configured_cli, write_changes,
};
pub use codepursuit_core::{TASK_PLAN_OPERATION, USER_ASK_OPERATION};
pub use config_change::PreparedConfiguration;
pub use config_file::{ConfigFileError, create_config, set_config, show_config, unset_config};
pub use data_usage::{DataUsageEntry, DataUsageError, DataUsageReport, data_usage};
pub use doctor::{
    DOCTOR_REPORT_V1, DoctorCheck, DoctorReport, DoctorStatus, observe_strong_sandbox,
};
pub use export::{
    RedactedToolResult, SESSION_EXPORT_SCHEMA_VERSION, SessionExport, SessionExportContent,
    SessionExportDisclosure, SessionExportItem, SessionExportReview, SessionExportTool,
    ToolResultContentKind, export_session, write_session_markdown,
};
pub use headless::{
    serve_headless, serve_headless_with_approval_binding, serve_headless_with_local_approvals,
};
pub use input::parse_attachment_path;
pub use interface::{
    ActiveBackgroundTask, ApprovalSnapshot, BackgroundTaskHistory, BackgroundTaskSnapshot,
    CommandAcknowledgement, CurrentAttemptObservation, CurrentProviderObservation,
    CurrentProviderRetry, DurableBatch, ExternalApprovalBinding, INTERFACE_PROTOCOL_V1,
    InterfaceCauseClass, InterfaceEnvelope, InterfaceError, InterfaceProblem, InterfaceQuery,
    ItemSelector, MAX_DURABLE_BATCH_EVENTS, MAX_INTERFACE_JSONL_BYTES, RuntimeCommand,
    RuntimeSnapshot, ServedCommand, SnapshotTurnState, TurnSnapshot, UserInteractionSnapshot,
    durable_batch, encode_command_jsonl, encode_external_approval_command_jsonl,
    encode_local_approval_command_jsonl, encode_query_jsonl, invocation_disclosure_jsonl,
    problem_jsonl, runtime_snapshot, runtime_snapshot_with_background_tasks, serve_one_command,
    serve_one_command_with_local_approvals, snapshot_jsonl, snapshot_jsonl_with_background_tasks,
};
pub use mcp_auth::McpAuthCommand;
pub use owner::{CancellableProviderPort, DispatchCancellation, RunExit};
pub use product::{
    INVOCATION_DISCLOSURE_SCHEMA_VERSION, InstructionSourceView, InstructionStatus,
    InvocationCredentialDisclosure, InvocationDisclosure, InvocationLinkedWorkspaceDisclosure,
    InvocationProviderDisclosure, InvocationProviderEgressDisclosure, InvocationSandboxDisclosure,
    InvocationWorkspaceDisclosure, PRODUCT_CONFIG_V2, Product, ProductConfig, ProductError,
    ResumeBindingStatus, ResumePreflight,
};
pub use provider_probe::{
    PROVIDER_PROBE_SCHEMA_VERSION, ProviderProbeCheck, ProviderProbeCheckStatus,
    ProviderProbeEvidenceClass, ProviderProbeFailureClass, ProviderProbeReport,
    ProviderProbeTarget, ProviderProbeTerminalOutcome, ProviderProbeVerification,
    probe_configured_provider, probe_extended_provider, run_provider_probe,
    verification_blocked_provider_probe,
};
pub use rewind::{
    RewindBlocker, RewindChange, RewindCoverage, RewindError, RewindLimitation, RewindOutcome,
    RewindPath, RewindPlan, RewindState, dry_run_rewind, rewind_attempt_id, rewind_or_recover,
};
pub(crate) use session::WorkspaceHandles;
pub use session::{
    BuiltinToolPolicy, SessionApproval, SessionRuntime, SessionRuntimeError,
    WorkspaceInstructionPolicy,
};
pub use session_catalog::{ProjectCatalogSource, ProjectPickerResult, ProjectSessionKey};
pub use session_delete::{
    SessionDeleteError, SessionDeleteReport, SessionDeleteRequest, SessionDeleteStatus,
    delete_sessions,
};
pub use session_picker::{select_project_session_paged, select_session, session_description};
pub use skill_import::{
    SkillImportPreview, SkillImportRequest, SkillImportTarget, apply_skill_import,
    preview_skill_import,
};
pub use tools::{
    BUILTIN_TOOL_SCHEMA_VERSION, BuiltinToolError, BuiltinToolExecution, BuiltinToolExecutor,
    BuiltinToolPlanner, DEFAULT_PROCESS_OUTPUT_READ_BYTES, GIT_DIFF_OPERATION, GIT_GLOB_OPERATION,
    GIT_READ_FILE_OPERATION, GIT_STATUS_OPERATION, MAX_PROCESS_CAPTURE_BYTES,
    MAX_PROCESS_INLINE_BYTES, MAX_PROCESS_OUTPUT_READ_BYTES, MAX_PROCESS_TIMEOUT_MILLISECONDS,
    PROCESS_OUTPUT_READ_OPERATION, PROCESS_RUN_OPERATION, PROCESS_TASK_OUTPUT_OPERATION,
    PROCESS_TASK_STATUS_OPERATION, PROCESS_TASK_STOP_OPERATION, REFERENCE_GLOB_OPERATION,
    REFERENCE_LIST_OPERATION, REFERENCE_READ_OPERATION, REFERENCE_SEARCH_OPERATION,
    UNMANAGED_PROCESS_MUTATION_COVERAGE, VERIFICATION_RUN_OPERATION, WORKSPACE_DELETE_OPERATION,
    WORKSPACE_GLOB_OPERATION, WORKSPACE_LIST_OPERATION, WORKSPACE_MOVE_OPERATION,
    WORKSPACE_PATCH_OPERATION, WORKSPACE_READ_OPERATION, WORKSPACE_SEARCH_OPERATION,
    WORKSPACE_WRITE_OPERATION,
};
pub use tui::{SelectedProjectSession, TuiDraftCache, TuiOutcome, serve_tui};
pub use usage_report::UsageReport;
pub use view::{
    ApprovalView, AttemptView, BackgroundProcessLaunchView, BackgroundTaskView,
    ContextBudgetAssessmentView, ContextDispatchKindView, ContextWindowView,
    DispatchNotStartedView, EffectRecoveryView, InputAttachmentView, InputImageCropView,
    InputImageFitView, InputImageOriginView, InputImageTransformView, ModelAttemptOutcomeView,
    PRODUCT_VIEW_SCHEMA_VERSION, PermissionReviewStatusView, PermissionReviewView,
    PermissionRuleView, ProductView, ProductViewContent, ProductViewItem,
    ProviderDiagnosticDispositionView, ProviderDiagnosticView, ProviderFailureClassView,
    ProviderObservationItemView, ProviderTerminalCauseView, ProviderUsageView, ReviewStateView,
    ReviewView, TaskPlanStepStatusView, TaskPlanStepView, TaskPlanView, ToolEffectView,
    ToolPrincipalKindView, ToolView, ToolViewState, UsageFinalityView, UsageSourceView,
};

use codepursuit_core::{
    JournalCommit, ManagedMutationConflictReason, ManagedMutationPhase,
    ManagedMutationRecoveryReason, ManagedMutationSettlement, ManagedMutationStatus, ReducerAction,
    ReducerCommand, SemanticLedgerEntry, ToolEffectPhase, reduce,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, WorkspaceApplyOutcome, WorkspaceFinalizeOutcome,
    WorkspaceFsError, WorkspaceWriteStage,
};
use codepursuit_protocol::{
    CommandId, EffectOutcome, ToolOutcomeCommittedPayload, WorkspaceMutationId,
};
use codepursuit_storage::{SqliteJournalError, SqliteRuntimeJournal};
use std::error::Error;
use std::fmt;
use std::io::Write;
use std::path::Path;

pub fn mcp_auth_command(
    config: &ProductConfig,
    command: McpAuthCommand,
    server_id: Option<&str>,
    cancellation: ProcessCancellation,
    output: &mut dyn Write,
) -> Result<(), String> {
    mcp_auth::run_mcp_auth_command(config, command, server_id, cancellation, output)
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWriteCommandIds {
    effect_started: CommandId,
    mutation_applied: CommandId,
    mutation_finalized: CommandId,
    mutation_settlement: CommandId,
    effect_outcome: CommandId,
    tool_outcome: CommandId,
    turn_terminal: CommandId,
}

impl ManagedWriteCommandIds {
    pub fn new(
        effect_started: CommandId,
        mutation_applied: CommandId,
        mutation_finalized: CommandId,
        mutation_settlement: CommandId,
        effect_outcome: CommandId,
        tool_outcome: CommandId,
        turn_terminal: CommandId,
    ) -> Self {
        Self {
            effect_started,
            mutation_applied,
            mutation_finalized,
            mutation_settlement,
            effect_outcome,
            tool_outcome,
            turn_terminal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedWriteStage {
    EffectStartDurable,
    Filesystem(WorkspaceWriteStage),
    FilesystemTargetDurable,
    MutationAppliedDurable,
    FilesystemFinalized,
    MutationFinalizedDurable,
    MutationConflictDurable,
    MutationRecoveryRequiredDurable,
    EffectOutcomeDurable,
    ToolOutcomeDurable,
    TurnRecoveryRequiredDurable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedWriteOutcome {
    Finalized(ToolOutcomeCommittedPayload),
    AlreadyFinalized(ToolOutcomeCommittedPayload),
    Conflict {
        payload: ToolOutcomeCommittedPayload,
        reason: ManagedMutationConflictReason,
    },
    RecoveryRequired {
        payload: ToolOutcomeCommittedPayload,
        reason: ManagedMutationRecoveryReason,
    },
}

#[derive(Debug)]
pub enum ManagedWriteError {
    Storage(SqliteJournalError),
    Platform(WorkspaceFsError),
    Reducer(codepursuit_core::ReducerError),
    MutationNotFound,
    ToolStateNotFound,
    UnexpectedJournalReceipt,
}

impl fmt::Display for ManagedWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(formatter, "managed-write storage failed: {error}"),
            Self::Platform(error) => write!(formatter, "managed-write platform failed: {error}"),
            Self::Reducer(error) => write!(formatter, "managed-write reducer failed: {error}"),
            Self::MutationNotFound => write!(formatter, "managed mutation is not Prepared"),
            Self::ToolStateNotFound => write!(formatter, "managed mutation Tool state is missing"),
            Self::UnexpectedJournalReceipt => {
                write!(formatter, "journal returned an invalid receipt")
            }
        }
    }
}

impl Error for ManagedWriteError {}

impl From<SqliteJournalError> for ManagedWriteError {
    fn from(error: SqliteJournalError) -> Self {
        Self::Storage(error)
    }
}

impl From<WorkspaceFsError> for ManagedWriteError {
    fn from(error: WorkspaceFsError) -> Self {
        Self::Platform(error)
    }
}

impl From<codepursuit_core::ReducerError> for ManagedWriteError {
    fn from(error: codepursuit_core::ReducerError) -> Self {
        Self::Reducer(error)
    }
}

pub struct ManagedWriteRuntime;

impl ManagedWriteRuntime {
    pub fn execute_or_recover(
        journal: &mut SqliteRuntimeJournal,
        cas_root: impl AsRef<Path>,
        workspace: &ManagedWorkspace,
        mutation_id: &WorkspaceMutationId,
        commands: &ManagedWriteCommandIds,
        observer: Option<&mut dyn FnMut(ManagedWriteStage)>,
    ) -> Result<ManagedWriteOutcome, ManagedWriteError> {
        Self::execute_with_stage(
            journal,
            cas_root,
            workspace,
            mutation_id,
            commands,
            None,
            observer,
        )
    }

    fn execute_with_stage(
        journal: &mut SqliteRuntimeJournal,
        cas_root: impl AsRef<Path>,
        workspace: &ManagedWorkspace,
        mutation_id: &WorkspaceMutationId,
        commands: &ManagedWriteCommandIds,
        reviewed_stage: Option<&codepursuit_core::PlatformFileIdentityV1>,
        mut observer: Option<&mut dyn FnMut(ManagedWriteStage)>,
    ) -> Result<ManagedWriteOutcome, ManagedWriteError> {
        journal.refresh()?;
        journal.verify_workspace_root_binding(workspace.binding())?;
        let record = journal
            .projection()
            .managed_mutations()
            .iter()
            .find(|record| record.mutation_id() == mutation_id)
            .cloned()
            .ok_or(ManagedWriteError::MutationNotFound)?;
        if record.workspace_id() != workspace.binding().workspace_id() {
            return Err(ManagedWriteError::Platform(
                WorkspaceFsError::WorkspaceBindingMismatch,
            ));
        }
        let status = journal
            .managed_mutation_status(mutation_id)
            .ok_or(ManagedWriteError::MutationNotFound)?;
        if matches!(
            status,
            ManagedMutationStatus::Conflict | ManagedMutationStatus::RecoveryRequired
        ) {
            let settlement = journal
                .projection()
                .managed_mutation_settlement(mutation_id)
                .ok_or(ManagedWriteError::UnexpectedJournalReceipt)?;
            return complete_managed_settlement(
                journal,
                &record,
                commands,
                settlement,
                &mut observer,
            );
        }
        let started_finalized = status == ManagedMutationStatus::Finalized;

        if journal.managed_mutation_phase(mutation_id) == Some(ManagedMutationPhase::Prepared) {
            let effect_phase = managed_effect_phase(journal, &record)?;
            let started_now = effect_phase == ToolEffectPhase::Prepared;
            let proposed = record
                .proposed()
                .map(|reference| journal.read_cas_blob(cas_root.as_ref(), reference))
                .transpose();
            let proposed = match proposed {
                Ok(proposed) => proposed,
                Err(error)
                    if effect_phase == ToolEffectPhase::Started
                        && matches!(error, SqliteJournalError::Cas { .. }) =>
                {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        ManagedMutationSettlement::RecoveryRequired(
                            ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
                        ),
                        &mut observer,
                    );
                }
                Err(error) => return Err(ManagedWriteError::Storage(error)),
            };
            if effect_phase == ToolEffectPhase::Prepared {
                let observed = workspace.inspect_expected_base(record.relative_target())?;
                let observed_destination = record
                    .move_destination()
                    .map(|destination| workspace.inspect_expected_base(destination))
                    .transpose()?;
                commit_action(
                    journal,
                    commands.effect_started.clone(),
                    ReducerAction::StartToolEffect {
                        attempt_id: record.tool_intent().attempt_id().clone(),
                        tool_call_id: record.tool_intent().tool_call_id().clone(),
                        intent_digest: record.tool_intent().intent_digest().clone(),
                        effect_id: record.tool_intent().effect_id().clone(),
                    },
                    Vec::new(),
                )?;
                notify(&mut observer, ManagedWriteStage::EffectStartDurable);
                let destination_is_absent = matches!(
                    (record.move_destination(), observed_destination.as_ref()),
                    (
                        Some(_),
                        Some(codepursuit_core::ExpectedWorkspaceBaseV1::Absent)
                    ) | (None, None)
                );
                if observed != *record.expected_base() || !destination_is_absent {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        ManagedMutationSettlement::Conflict(
                            ManagedMutationConflictReason::ExpectedBaseChanged,
                        ),
                        &mut observer,
                    );
                }
            } else if effect_phase != ToolEffectPhase::Started {
                return Err(ManagedWriteError::UnexpectedJournalReceipt);
            }

            let apply = {
                let mut forward = |stage| {
                    notify(&mut observer, ManagedWriteStage::Filesystem(stage));
                };
                if !started_now
                    && record.operation() == codepursuit_core::ManagedMutationOperation::Create
                    && managed_call(journal, &record)
                        .and_then(|call| call.intent())
                        .is_some_and(|intent| {
                            intent.principal().id() == codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID
                        })
                {
                    match reviewed_stage {
                        Some(identity) => workspace.resume_staged_create(
                            &record,
                            proposed.as_deref(),
                            identity,
                            &mut forward,
                        ),
                        None => Ok(WorkspaceApplyOutcome::RecoveryRequired),
                    }
                } else {
                    workspace.apply_or_reconcile(&record, proposed.as_deref(), &mut forward)
                }
            };
            match apply {
                Ok(WorkspaceApplyOutcome::DurablyApplied) => {
                    notify(&mut observer, ManagedWriteStage::FilesystemTargetDurable);
                    let revision = journal.projection().revision();
                    journal.record_managed_mutation_applied(
                        commands.mutation_applied.clone(),
                        revision,
                        mutation_id.clone(),
                        workspace.binding(),
                    )?;
                    notify(&mut observer, ManagedWriteStage::MutationAppliedDurable);
                }
                Ok(WorkspaceApplyOutcome::Conflict) => {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        if started_now {
                            ManagedMutationSettlement::Conflict(
                                ManagedMutationConflictReason::ExpectedBaseChanged,
                            )
                        } else {
                            ManagedMutationSettlement::RecoveryRequired(
                                ManagedMutationRecoveryReason::NamespaceChanged,
                            )
                        },
                        &mut observer,
                    );
                }
                Ok(WorkspaceApplyOutcome::RecoveryRequired) => {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        ManagedMutationSettlement::RecoveryRequired(
                            ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
                        ),
                        &mut observer,
                    );
                }
                Err(error) => {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        ManagedMutationSettlement::RecoveryRequired(classify_apply_error(error)),
                        &mut observer,
                    );
                }
            }
        }

        if journal.managed_mutation_phase(mutation_id) == Some(ManagedMutationPhase::Applied) {
            let finalize = {
                let mut forward = |stage| {
                    notify(&mut observer, ManagedWriteStage::Filesystem(stage));
                };
                workspace.finalize_or_reconcile(&record, &mut forward)
            };
            match finalize {
                Ok(WorkspaceFinalizeOutcome::Finalized)
                | Ok(WorkspaceFinalizeOutcome::AlreadyFinalized) => {
                    notify(&mut observer, ManagedWriteStage::FilesystemFinalized);
                    let revision = journal.projection().revision();
                    journal.finalize_managed_mutation(
                        commands.mutation_finalized.clone(),
                        revision,
                        mutation_id.clone(),
                        workspace.binding(),
                    )?;
                    notify(&mut observer, ManagedWriteStage::MutationFinalizedDurable);
                }
                Ok(WorkspaceFinalizeOutcome::RecoveryRequired) => {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        ManagedMutationSettlement::RecoveryRequired(
                            ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
                        ),
                        &mut observer,
                    );
                }
                Err(error) => {
                    return begin_managed_settlement(
                        journal,
                        &record,
                        commands,
                        workspace,
                        ManagedMutationSettlement::RecoveryRequired(classify_finalize_error(error)),
                        &mut observer,
                    );
                }
            }
        }

        if journal.managed_mutation_phase(mutation_id) != Some(ManagedMutationPhase::Finalized) {
            return begin_managed_settlement(
                journal,
                &record,
                commands,
                workspace,
                ManagedMutationSettlement::RecoveryRequired(
                    ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
                ),
                &mut observer,
            );
        }
        let payload = commit_effect_and_tool_outcome(
            journal,
            &record,
            commands,
            EffectOutcome::Applied,
            &mut observer,
        )?;

        Ok(if started_finalized {
            ManagedWriteOutcome::AlreadyFinalized(payload)
        } else {
            ManagedWriteOutcome::Finalized(payload)
        })
    }
}

fn begin_managed_settlement(
    journal: &mut SqliteRuntimeJournal,
    record: &codepursuit_core::ManagedMutationRecordV1,
    commands: &ManagedWriteCommandIds,
    workspace: &ManagedWorkspace,
    settlement: ManagedMutationSettlement,
    observer: &mut Option<&mut dyn FnMut(ManagedWriteStage)>,
) -> Result<ManagedWriteOutcome, ManagedWriteError> {
    let revision = journal.projection().revision();
    match settlement {
        ManagedMutationSettlement::Conflict(reason) => {
            journal.record_managed_mutation_conflict(
                commands.mutation_settlement.clone(),
                revision,
                record.mutation_id().clone(),
                workspace.binding(),
                reason,
            )?;
            notify(observer, ManagedWriteStage::MutationConflictDurable);
        }
        ManagedMutationSettlement::RecoveryRequired(reason) => {
            journal.require_managed_mutation_recovery(
                commands.mutation_settlement.clone(),
                revision,
                record.mutation_id().clone(),
                workspace.binding(),
                reason,
            )?;
            notify(observer, ManagedWriteStage::MutationRecoveryRequiredDurable);
        }
    }
    complete_managed_settlement(journal, record, commands, settlement, observer)
}

fn complete_managed_settlement(
    journal: &mut SqliteRuntimeJournal,
    record: &codepursuit_core::ManagedMutationRecordV1,
    commands: &ManagedWriteCommandIds,
    settlement: ManagedMutationSettlement,
    observer: &mut Option<&mut dyn FnMut(ManagedWriteStage)>,
) -> Result<ManagedWriteOutcome, ManagedWriteError> {
    if journal
        .projection()
        .managed_mutation_settlement(record.mutation_id())
        != Some(settlement)
    {
        return Err(ManagedWriteError::UnexpectedJournalReceipt);
    }
    let effect_outcome = match settlement {
        ManagedMutationSettlement::Conflict(_) => EffectOutcome::Failed,
        ManagedMutationSettlement::RecoveryRequired(_) => EffectOutcome::OutcomeUnknown,
    };
    let payload =
        commit_effect_and_tool_outcome(journal, record, commands, effect_outcome, observer)?;
    if matches!(settlement, ManagedMutationSettlement::RecoveryRequired(_))
        && journal
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.terminal().is_none())
    {
        commit_action(
            journal,
            commands.turn_terminal.clone(),
            ReducerAction::RequireRecovery,
            Vec::new(),
        )?;
        notify(observer, ManagedWriteStage::TurnRecoveryRequiredDurable);
    }
    Ok(match settlement {
        ManagedMutationSettlement::Conflict(reason) => {
            ManagedWriteOutcome::Conflict { payload, reason }
        }
        ManagedMutationSettlement::RecoveryRequired(reason) => {
            ManagedWriteOutcome::RecoveryRequired { payload, reason }
        }
    })
}

fn classify_apply_error(error: WorkspaceFsError) -> ManagedMutationRecoveryReason {
    match error {
        WorkspaceFsError::AtomicPublicationOutcomeUnknown => {
            ManagedMutationRecoveryReason::AtomicPublicationOutcomeUnknown
        }
        WorkspaceFsError::DirectoryDurabilityUnknown => {
            ManagedMutationRecoveryReason::DirectoryDurabilityUnknown
        }
        WorkspaceFsError::WorkspaceRootChanged | WorkspaceFsError::ParentNamespaceChanged => {
            ManagedMutationRecoveryReason::NamespaceChanged
        }
        WorkspaceFsError::UnsupportedPlatform
        | WorkspaceFsError::RequiredPrimitiveUnavailable
        | WorkspaceFsError::WorkspaceBindingMismatch
        | WorkspaceFsError::CrossDevice
        | WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        | WorkspaceFsError::GitMetadataDisallowed
        | WorkspaceFsError::UnsafeFileType
        | WorkspaceFsError::FileTooLarge
        | WorkspaceFsError::HardlinkTargetDisallowed
        | WorkspaceFsError::UnsafeOwnershipOrPermissions
        | WorkspaceFsError::ExpectedBaseConflict
        | WorkspaceFsError::AuxiliaryNameCollision
        | WorkspaceFsError::ProposedContentCorrupt
        | WorkspaceFsError::RecoveryRequired
        | WorkspaceFsError::Io { .. } => ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
    }
}

fn classify_finalize_error(error: WorkspaceFsError) -> ManagedMutationRecoveryReason {
    match error {
        WorkspaceFsError::DirectoryDurabilityUnknown => {
            ManagedMutationRecoveryReason::DirectoryDurabilityUnknown
        }
        WorkspaceFsError::WorkspaceRootChanged | WorkspaceFsError::ParentNamespaceChanged => {
            ManagedMutationRecoveryReason::NamespaceChanged
        }
        WorkspaceFsError::AtomicPublicationOutcomeUnknown => {
            ManagedMutationRecoveryReason::AtomicPublicationOutcomeUnknown
        }
        WorkspaceFsError::UnsupportedPlatform
        | WorkspaceFsError::RequiredPrimitiveUnavailable
        | WorkspaceFsError::WorkspaceBindingMismatch
        | WorkspaceFsError::CrossDevice
        | WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        | WorkspaceFsError::GitMetadataDisallowed
        | WorkspaceFsError::UnsafeFileType
        | WorkspaceFsError::FileTooLarge
        | WorkspaceFsError::HardlinkTargetDisallowed
        | WorkspaceFsError::UnsafeOwnershipOrPermissions
        | WorkspaceFsError::ExpectedBaseConflict
        | WorkspaceFsError::AuxiliaryNameCollision
        | WorkspaceFsError::ProposedContentCorrupt
        | WorkspaceFsError::RecoveryRequired
        | WorkspaceFsError::Io { .. } => ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
    }
}

fn commit_effect_and_tool_outcome(
    journal: &mut SqliteRuntimeJournal,
    record: &codepursuit_core::ManagedMutationRecordV1,
    commands: &ManagedWriteCommandIds,
    effect_outcome: EffectOutcome,
    observer: &mut Option<&mut dyn FnMut(ManagedWriteStage)>,
) -> Result<ToolOutcomeCommittedPayload, ManagedWriteError> {
    let effect_phase = managed_effect_phase(journal, record)?;
    if effect_phase == ToolEffectPhase::Started {
        commit_action(
            journal,
            commands.effect_outcome.clone(),
            ReducerAction::RecordToolEffectOutcome {
                attempt_id: record.tool_intent().attempt_id().clone(),
                tool_call_id: record.tool_intent().tool_call_id().clone(),
                intent_digest: record.tool_intent().intent_digest().clone(),
                effect_id: record.tool_intent().effect_id().clone(),
                outcome: effect_outcome,
                result: None,
            },
            Vec::new(),
        )?;
        notify(observer, ManagedWriteStage::EffectOutcomeDurable);
    } else if effect_phase != ToolEffectPhase::OutcomeRecorded(effect_outcome) {
        return Err(ManagedWriteError::UnexpectedJournalReceipt);
    }

    if let Some(payload) = committed_payload(journal, record) {
        return Ok(payload);
    }
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action: ReducerAction::CommitToolOutcome {
                attempt_id: record.tool_intent().attempt_id().clone(),
                tool_call_id: record.tool_intent().tool_call_id().clone(),
                intent_digest: record.tool_intent().intent_digest().clone(),
            },
        },
    )?;
    let outcome = match reduction.events() {
        [codepursuit_core::ReducerEvent::ToolOutcomeCommitted { outcome, .. }] => outcome.clone(),
        _ => return Err(ManagedWriteError::UnexpectedJournalReceipt),
    };
    let payload = ToolOutcomeCommittedPayload {
        attempt_id: record.tool_intent().attempt_id().clone(),
        tool_call_id: record.tool_intent().tool_call_id().clone(),
        outcome: outcome.clone(),
    };
    let receipt = journal.commit(
        commands.tool_outcome.clone(),
        expected_revision,
        reduction,
        vec![SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: record.tool_intent().turn_id().clone(),
            attempt_id: record.tool_intent().attempt_id().clone(),
            tool_call_id: record.tool_intent().tool_call_id().clone(),
            intent_digest: record.tool_intent().intent_digest().clone(),
            outcome,
        }],
    )?;
    if !matches!(
        receipt,
        JournalCommit::Committed | JournalCommit::AlreadyCommitted
    ) {
        return Err(ManagedWriteError::UnexpectedJournalReceipt);
    }
    notify(observer, ManagedWriteStage::ToolOutcomeDurable);
    Ok(payload)
}

fn managed_call<'a>(
    journal: &'a SqliteRuntimeJournal,
    record: &codepursuit_core::ManagedMutationRecordV1,
) -> Option<&'a codepursuit_core::ToolCallState> {
    journal
        .projection()
        .current_turn()
        .and_then(|turn| {
            turn.attempts()
                .iter()
                .find(|attempt| attempt.id() == record.tool_intent().attempt_id())
        })
        .and_then(|attempt| {
            attempt
                .tool_calls()
                .iter()
                .find(|call| call.tool_call_id() == record.tool_intent().tool_call_id())
        })
}

fn managed_effect_phase(
    journal: &SqliteRuntimeJournal,
    record: &codepursuit_core::ManagedMutationRecordV1,
) -> Result<ToolEffectPhase, ManagedWriteError> {
    managed_call(journal, record)
        .and_then(|call| {
            call.effects()
                .iter()
                .find(|effect| effect.effect_id() == record.tool_intent().effect_id())
        })
        .map(|effect| effect.phase())
        .ok_or(ManagedWriteError::ToolStateNotFound)
}

fn committed_payload(
    journal: &SqliteRuntimeJournal,
    record: &codepursuit_core::ManagedMutationRecordV1,
) -> Option<ToolOutcomeCommittedPayload> {
    let call = managed_call(journal, record)?;
    Some(ToolOutcomeCommittedPayload {
        attempt_id: record.tool_intent().attempt_id().clone(),
        tool_call_id: record.tool_intent().tool_call_id().clone(),
        outcome: call.committed_outcome()?.clone(),
    })
}

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command_id: CommandId,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) -> Result<(), ManagedWriteError> {
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action,
        },
    )?;
    let receipt = journal.commit(command_id, expected_revision, reduction, ledger)?;
    if matches!(
        receipt,
        JournalCommit::Committed | JournalCommit::AlreadyCommitted
    ) {
        Ok(())
    } else {
        Err(ManagedWriteError::UnexpectedJournalReceipt)
    }
}

fn notify(observer: &mut Option<&mut dyn FnMut(ManagedWriteStage)>, stage: ManagedWriteStage) {
    if let Some(observer) = observer.as_deref_mut() {
        observer(stage);
    }
}
