//! Provider-neutral runtime domain and ports.

mod context;
mod input;
mod journal;
mod mutation;
mod provider;
mod provider_output;
mod reducer;
mod runtime;
mod tool;

pub use context::{
    AssistantContinuation, CommittedAssistantItem, CompiledContext, ContextBudget,
    ContextBudgetAssessment, ContextBudgetConsumer, ContextBudgetError, ContextBudgetMode,
    ContextCompiler, ContextError, ContextEstimateSource, ContextFragment, ContextFragmentContent,
    ContextFragmentKind, ContextFragmentSource, ContextInputSample, ContextInstruction,
    ContextLimitSource, ContextRequestEstimate, ContextRequestPrefix, ContextReserveSource,
    ContextSensitivity, ContextSummary, DEFAULT_CONTEXT_BUDGET_BYTES, MAX_CONTEXT_FRAGMENT_BYTES,
    ModelContextLimits, WorkspaceInstructionScope,
};
pub use input::{
    ContextAttachment, ContextAttachmentReader, InputAttachment, InputAttachmentLineRange,
    InputAttachmentPath, InputAttachmentSelection, InputImageCropV1, InputImageFitV1,
    InputImageOrigin, InputImageTransformV1, MAX_CONTEXT_IMAGE_BYTES, MAX_INPUT_IMAGE_BYTES,
    MAX_INPUT_MATERIAL_BYTES, UserInput,
};
pub use journal::{
    ExecutionEventRecord, ExecutionTransaction, ReplayError, ReplayedRuntimeState,
    SemanticLedgerEntry, TurnInputSource, replay_records,
};
pub use mutation::{
    CAS_REFERENCE_SCHEMA_VERSION_V1, CasBlobReferenceV1, CasSensitivity, ExpectedWorkspaceBaseV1,
    InvalidManagedMutation, MANAGED_MUTATION_OPERATION_NAME_V1,
    MANAGED_MUTATION_RECORD_SCHEMA_VERSION_V1, MAX_MANAGED_BLOB_BYTES,
    ManagedMutationConflictReason, ManagedMutationOperation, ManagedMutationPhase,
    ManagedMutationRecordV1, ManagedMutationRecoveryReason, ManagedMutationSettlement,
    ManagedMutationStatus, PLATFORM_IDENTITY_VERSION_V1, PlatformFileIdentityV1, Sha256Digest,
    ToolIntentBindingV1, WORKSPACE_RELATIVE_PATH_VERSION_V1, WorkspaceRelativePathV1,
    WorkspaceRootBindingV1,
};
pub use provider::{
    AccountProfileIdentity, BoundedProviderText, InvalidProviderContract,
    MAX_PROVIDER_CONTINUATION_BYTES, ProviderApiSurfaceV1, ProviderContinuationCheckpoint,
    ProviderContinuationInput, ProviderContinuationOffer, ProviderDiagnostic,
    ProviderDiagnosticDisposition, ProviderEndpointV1, ProviderFailureClass, ProviderKind,
    ProviderModelIdentity, ProviderProfileIdentity, ProviderRequestModels, ProviderRetryAdvice,
    ProviderServiceTier, ProviderSpeed, ProviderTargetV1, ProviderTerminal, ProviderTerminalCause,
    ProviderTransportOptionsFingerprint, ProviderUsage, SafeProviderError, UsageFinality,
    UsageSource,
};
pub use provider_output::{
    ObservedAssistantItem, ObservedAssistantItemMetadata, PROVIDER_OUTPUT_PAGE_SEPARATOR,
    ProviderOutputObservation, ProviderOutputObservationMetadata, ProviderOutputPageHeader,
    encode_provider_output_page_header,
};

pub use reducer::{
    ContextCompactionRejection, LocalShellState, MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES,
    ModelAttemptOutcome, ModelAttemptState, ProviderDispatchNotStarted, ReducerAction,
    ReducerCommand, ReducerError, ReducerEvent, Reduction, RequestRuleDigest, ResponseRejection,
    ReviewState, SessionState, TurnLifecycle, TurnState, TurnTerminalState, reduce,
};
pub use runtime::{
    ApprovalPort, ApprovalResolution, EffectCancellationRequest, EffectDispatch,
    EffectExecutionRequest, EffectExecutor, FinalizedToolCall, InputConsumption, JournalCommit,
    MAX_RESPONSE_REPLAY_BYTES, PendingTurnGuidance, PreparedContextCompaction,
    ProviderCancellationOutcome, ProviderEvent, ProviderPort, ProviderRequest, RuntimeDriver,
    RuntimeDriverError, RuntimeIds, RuntimeJournal, RuntimePortError, RuntimePortErrorKind,
    RuntimeProgress, RuntimeStep, ToolAuthorizer, ToolHandlerReturn, ToolPlanner,
};
pub use tool::{
    ApprovalState, AuthorizationDecision, BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectRecovery,
    GOAL_REPORT_OPERATION, IdempotencyKey, IntentDigest, InvalidToolIntent, InvalidToolPrincipal,
    InvalidToolProposal, LOCAL_REWIND_PRINCIPAL_ID, MAX_TOOL_NAME_BYTES, PlannedEffect,
    TASK_PLAN_OPERATION, ToolCallState, ToolEffectPhase, ToolEffectState, ToolIntent,
    ToolPrincipal, ToolPrincipalKind, ToolProposal, USER_ASK_OPERATION,
    is_builtin_user_interaction_intent,
};
