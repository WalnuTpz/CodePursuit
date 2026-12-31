//! SQLite, journal, migration, and content-addressed-storage adapters.

mod cas;
mod checkpoint;
mod goal;
mod mutation;
mod recovery_codec;
mod sqlite;

pub use cas::{
    BlobRole, CAS_DIGEST_ALGORITHM_V1, CAS_LAYOUT_VERSION_V1, CasPublishStage,
    MAX_TOOL_OUTPUT_ARTIFACT_BYTES, MutationBlobInput, has_cas_marker,
};
pub use checkpoint::{
    AnthropicThinkingSelection, Checkpoint, GeminiThinkingSelection, InvalidSessionDescriptor,
    SessionCollaborationMode, SessionDescriptor, SessionLineage,
};
pub use codepursuit_core::{CasSensitivity, WorkspaceRelativePathV1};
pub use goal::{
    GoalDispatchDenial, GoalDispatchStart, GoalReportResult, GoalRequestContext, GoalRequestScope,
    GoalRequestTicket, GoalStatus, GoalStorageError, SessionGoal, SessionGoalStore,
};
pub use mutation::{
    MutationPrepareStage, OrphanBlob, PendingBlob, PendingMutation, PrepareMutationOutcome,
    PrepareMutationRequest, StartupRecoveryReport, UnknownCasEntry,
};
pub use rusqlite::InterruptHandle as SqliteInterruptHandle;
pub use sqlite::JournalOpen;
pub use sqlite::MAX_BACKGROUND_CODING_TASKS;
pub use sqlite::coding_tasks::CodingIntegrationPoint;
pub use sqlite::{
    BackgroundCodingDispatchBarrier, BackgroundCodingFileIdentity,
    BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat, BackgroundCodingRoot,
    BackgroundCodingRootLifetime, BackgroundCodingRootSpec, BackgroundCodingSetupPhase,
    BackgroundCodingTask, BackgroundCodingTaskSpec, BackgroundCodingTaskState,
    BackgroundProcessTask, BackgroundProcessTaskSpec, BackgroundProcessTaskState,
    BackgroundResearchTask, BackgroundResearchTaskSpec, BackgroundResearchTaskState,
    BackupChildPresence, BackupChildReference, CodingApprovalFeedback,
    CodingApprovalFeedbackRequest, CodingCheckOutput, CodingCheckOutputRequest, CodingCheckRecord,
    CodingCheckRecordRequest, CodingGuidanceAcceptance, CodingGuidanceObservation,
    CodingGuidanceReadRequest, CodingInvocation, CommittedTurnAnswer, DATABASE_SCHEMA_VERSION,
    DEFAULT_TOOL_OUTPUT_PAGE_BYTES, DatabaseBackupSummary, DeleteCasCandidate,
    DeleteChildDatabaseInfo, DeleteChildDatabaseRoot, DeleteChildKind, DeleteChildRef,
    DeleteChildReference, DeleteSessionSummary, DeleteUnresolvedKind, DeleteUnresolvedSummary,
    DurableCounts, FollowUpQueueEntry, FollowUpQueueKind, InputAttempt, InputSubmission,
    LocalInputMaterial, MAX_BACKGROUND_PROCESS_TASKS, MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS,
    MAX_BACKGROUND_RESEARCH_TASKS, MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES, MAX_FOLLOW_UP_QUEUE_ITEMS,
    MAX_INPUT_MATERIAL_BYTES, MAX_INPUT_MATERIALS, MAX_MCP_RESULT_READ_BYTES,
    MAX_PROVIDER_OUTPUT_READ_BYTES, MAX_RECOVERED_INPUT_BYTES, MAX_RECOVERED_INPUTS,
    MAX_TOOL_OUTPUT_PAGE_BYTES, MAX_WEB_SOURCE_READ_BYTES, MIN_MCP_RESULT_READ_BYTES,
    MIN_PROVIDER_OUTPUT_READ_BYTES, MIN_WEB_SOURCE_READ_BYTES, McpResultPage,
    PendingChildCandidate, PendingCodingRootCandidate, PendingSessionDelete, ProviderOutputPage,
    ProviderOutputRecord, RecoveredInput, RecoveredInputState, RecoveryEditSnapshot,
    ResearchAnswerItem, ResearchInvocation, SQLITE_BUSY_TIMEOUT_MS, SessionCatalogCursor,
    SessionCatalogDirection, SessionCatalogEntry, SessionCatalogPage, SessionCatalogReader,
    SessionCheckPreview, SessionDeleteCleanupProgress, SessionDeletePreview, SessionDeleteScope,
    SessionFirstRequestPreview, SessionForkRequest, SessionInputDraft, SessionResumePreview,
    SqliteCommitStage, SqliteDiagnostics, SqliteJournalError, SqliteRuntimeJournal, ToolOutputPage,
    ToolOutputStore, WebSourcePage, backup_database, page_retained_background_output,
    read_coding_approval_feedback, read_coding_check_output, read_coding_check_record,
    read_coding_guidance, read_committed_turn_answer, read_stopped_coding_descriptor,
    unlink_bound_cas_candidate, validate_database_backup,
};
