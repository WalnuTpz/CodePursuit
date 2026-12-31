use crate::tool::{MAX_TOOL_ARGUMENT_BYTES, is_approval_free_builtin_intent};
use crate::{
    AssistantContinuation, AuthorizationDecision, CommittedAssistantItem, CompiledContext,
    ContextCompactionRejection, ContextCompiler, ContextError, ContextSummary, EffectRecovery,
    IntentDigest, MANAGED_MUTATION_OPERATION_NAME_V1, ModelAttemptState, PlannedEffect,
    ProviderContinuationCheckpoint, ProviderContinuationInput, ProviderContinuationOffer,
    ProviderDiagnostic, ProviderRetryAdvice, ProviderTerminal, ProviderUsage, ReducerAction,
    ReducerCommand, ReducerError, Reduction, ResponseRejection, SemanticLedgerEntry, SessionState,
    ToolEffectPhase, ToolIntent, ToolPrincipalKind, ToolProposal, TurnInputSource,
    TurnTerminalState, UserInput, is_builtin_user_interaction_intent, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CommandId, ContextEpoch, EffectId,
    EffectOutcome, ModelAttemptId, SessionId, ToolCallId, ToolResult, TurnFailureReason, TurnId,
};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

pub const MAX_RESPONSE_REPLAY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimePortErrorKind {
    Other,
    ToolPlanningRejected,
    ToolPreparationRejected,
    ProviderDispatchNotStarted,
    WorkspaceInstructionsRejected,
    ProviderDispatchOutcomeUnknown,
    Busy,
    RevisionConflict {
        expected: codepursuit_protocol::Revision,
        current: codepursuit_protocol::Revision,
    },
    CommandIdConflict {
        command_id: CommandId,
    },
    CommitOutcomeUnknown {
        command_id: CommandId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePortError {
    kind: RuntimePortErrorKind,
    detail: String,
}

impl RuntimePortError {
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            kind: RuntimePortErrorKind::Other,
            detail: detail.into(),
        }
    }

    pub fn with_kind(kind: RuntimePortErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    pub fn kind(&self) -> &RuntimePortErrorKind {
        &self.kind
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for RuntimePortError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.detail)
    }
}

impl Error for RuntimePortError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalCommit {
    Committed,
    AlreadyCommitted,
}

/// The exact durable input transferred to a user-input acceptance transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputConsumption {
    Queue { queue_id: String },
    Composer { version: u64 },
    Recovery { recovery_id: String, version: u64 },
    Pending { recovery_id: String, version: u64 },
}

pub trait RuntimeJournal {
    fn projection(&self) -> &SessionState;

    fn ledger(&self) -> &[SemanticLedgerEntry];

    /// Number of leading entries inherited from other Sessions. Their Turn IDs
    /// are independent of the current Session's Turn IDs.
    fn inherited_ledger_entries(&self) -> usize {
        self.inherited_session_ends().last().copied().unwrap_or(0)
    }

    /// Exclusive end of each nonempty ancestor segment, in ledger order.
    fn inherited_session_ends(&self) -> &[usize] {
        &[]
    }

    fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: codepursuit_protocol::Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimePortError>;

    /// Commit an accepted user input and its explicitly identified source in
    /// the same transaction. Journals without durable input reject a source.
    fn commit_start_turn(
        &mut self,
        command_id: CommandId,
        expected_revision: codepursuit_protocol::Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
        consumption: Option<&InputConsumption>,
    ) -> Result<JournalCommit, RuntimePortError> {
        if consumption.is_some() {
            return Err(RuntimePortError::new(
                "this runtime journal cannot atomically consume durable input",
            ));
        }
        self.commit(command_id, expected_revision, reduction, ledger_delta)
    }
}

pub trait RuntimeIds {
    fn next_command_id(&mut self) -> Result<CommandId, RuntimePortError>;
    fn next_attempt_id(&mut self) -> Result<ModelAttemptId, RuntimePortError>;
    fn next_approval_id(&mut self) -> Result<ApprovalId, RuntimePortError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRequest {
    Start {
        attempt_id: ModelAttemptId,
        context: CompiledContext,
    },
    Continue {
        attempt_id: ModelAttemptId,
        context: CompiledContext,
    },
    NativeContinuation {
        attempt_id: ModelAttemptId,
        original_input: ProviderContinuationInput,
        checkpoints: Vec<ProviderContinuationCheckpoint>,
    },
}

impl ProviderRequest {
    pub fn attempt_id(&self) -> &ModelAttemptId {
        match self {
            Self::Start { attempt_id, .. }
            | Self::Continue { attempt_id, .. }
            | Self::NativeContinuation { attempt_id, .. } => attempt_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCancellationOutcome {
    LocalTransportAborted,
    ProviderConfirmedCancelled,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    AssistantItemStarted {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
    },
    AssistantTextDelta {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        fragment: String,
    },
    PublicReasoningDelta {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        fragment: String,
    },
    AssistantContinuation {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        continuation: AssistantContinuation,
    },
    ToolCallStarted {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        name: String,
    },
    ToolArgumentsDelta {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        fragment: String,
    },
    ToolCallFinalized {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        arguments: String,
    },
    AssistantProposalAccepted {
        attempt_id: ModelAttemptId,
        assistant_item_ids: Vec<AssistantItemId>,
        tool_call_ids: Vec<ToolCallId>,
    },
    AssistantItemFinalized {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
    },
    /// Finalizes the item as usual and identifies it as progress for single-turn display.
    AssistantCommentaryFinalized {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
    },
    UsageObserved {
        attempt_id: ModelAttemptId,
        usage: ProviderUsage,
    },
    DiagnosticObserved {
        attempt_id: ModelAttemptId,
        diagnostic: ProviderDiagnostic,
    },
    ContinuationOffered {
        attempt_id: ModelAttemptId,
        offer: ProviderContinuationOffer,
    },
    TransportEnded {
        attempt_id: ModelAttemptId,
    },
    Terminal {
        attempt_id: ModelAttemptId,
        terminal: ProviderTerminal,
    },
}

impl ProviderEvent {
    pub fn attempt_id(&self) -> &ModelAttemptId {
        match self {
            Self::AssistantItemStarted { attempt_id, .. }
            | Self::AssistantTextDelta { attempt_id, .. }
            | Self::PublicReasoningDelta { attempt_id, .. }
            | Self::AssistantContinuation { attempt_id, .. }
            | Self::ToolCallStarted { attempt_id, .. }
            | Self::ToolArgumentsDelta { attempt_id, .. }
            | Self::ToolCallFinalized { attempt_id, .. }
            | Self::AssistantProposalAccepted { attempt_id, .. }
            | Self::AssistantItemFinalized { attempt_id, .. }
            | Self::AssistantCommentaryFinalized { attempt_id, .. }
            | Self::UsageObserved { attempt_id, .. }
            | Self::DiagnosticObserved { attempt_id, .. }
            | Self::ContinuationOffered { attempt_id, .. }
            | Self::TransportEnded { attempt_id }
            | Self::Terminal { attempt_id, .. } => attempt_id,
        }
    }
}

pub trait ProviderPort {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError>;

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedToolCall {
    attempt_id: ModelAttemptId,
    tool_call_id: ToolCallId,
    name: String,
    arguments: String,
}

impl FinalizedToolCall {
    pub fn attempt_id(&self) -> &ModelAttemptId {
        &self.attempt_id
    }

    pub fn tool_call_id(&self) -> &ToolCallId {
        &self.tool_call_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn arguments(&self) -> &str {
        &self.arguments
    }

    fn proposal(&self) -> Result<ToolProposal, RuntimeDriverError> {
        ToolProposal::new(
            self.tool_call_id.clone(),
            self.name.clone(),
            self.arguments.clone(),
        )
        .map_err(|_| RuntimeDriverError::InvalidProviderSequence("invalid finalized Tool call"))
    }
}

pub trait ToolPlanner {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError>;

    /// Reports whether this canonical intent is a locally trusted independent
    /// read for bounded same-response batching. Planners must opt in explicitly.
    fn is_independent_read(&self, _intent: &ToolIntent) -> bool {
        false
    }

    fn after_tool_batch(
        &mut self,
        _session_id: &SessionId,
        _turn_id: &TurnId,
        _attempt: &ModelAttemptState,
    ) -> Result<Vec<ToolIntent>, RuntimePortError> {
        Ok(Vec::new())
    }

    fn continuation_stop_reason(&mut self, _turn: &crate::TurnState) -> Option<TurnFailureReason> {
        None
    }
}

enum ToolPlan {
    Accepted(ToolIntent),
    Rejected { message: String },
}

enum DurableToolAuthorization {
    Approved,
    Denied,
    Blocked(RuntimeStep),
}

pub trait ToolAuthorizer {
    fn authorize(&mut self, intent: &ToolIntent)
    -> Result<AuthorizationDecision, RuntimePortError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalResolution {
    pub decision: ApprovalDecision,
    pub rejection_note: Option<String>,
}

pub trait ApprovalPort {
    /// The original request's rules are shared by the whole tool batch.
    fn request_rules(
        &self,
        _attempt: &ModelAttemptId,
    ) -> Option<std::sync::Arc<[crate::RequestRuleDigest]>> {
        None
    }

    fn decide(
        &mut self,
        approval_id: &ApprovalId,
        intent: &ToolIntent,
    ) -> Result<Option<ApprovalResolution>, RuntimePortError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectExecutionRequest {
    attempt_id: ModelAttemptId,
    intent: ToolIntent,
    effect: PlannedEffect,
}

impl EffectExecutionRequest {
    fn new(attempt_id: ModelAttemptId, intent: ToolIntent, effect: PlannedEffect) -> Self {
        Self {
            attempt_id,
            intent,
            effect,
        }
    }

    pub fn attempt_id(&self) -> &ModelAttemptId {
        &self.attempt_id
    }

    pub fn intent(&self) -> &ToolIntent {
        &self.intent
    }

    pub fn effect(&self) -> &PlannedEffect {
        &self.effect
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct EffectDispatch {
    request: EffectExecutionRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectCancellationRequest {
    attempt_id: ModelAttemptId,
    intent: ToolIntent,
    effect: PlannedEffect,
}

impl EffectCancellationRequest {
    fn new(attempt_id: ModelAttemptId, intent: ToolIntent, effect: PlannedEffect) -> Self {
        Self {
            attempt_id,
            intent,
            effect,
        }
    }

    pub fn attempt_id(&self) -> &ModelAttemptId {
        &self.attempt_id
    }

    pub fn intent(&self) -> &ToolIntent {
        &self.intent
    }

    pub fn effect(&self) -> &PlannedEffect {
        &self.effect
    }
}

impl EffectDispatch {
    fn new(request: EffectExecutionRequest) -> Self {
        Self { request }
    }

    pub fn request(&self) -> &EffectExecutionRequest {
        &self.request
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolHandlerReturn {
    effect_id: EffectId,
    outcome: EffectOutcome,
    result: ToolResult,
}

impl ToolHandlerReturn {
    pub fn new(effect_id: EffectId, outcome: EffectOutcome, result: ToolResult) -> Self {
        Self {
            effect_id,
            outcome,
            result,
        }
    }

    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    pub fn outcome(&self) -> EffectOutcome {
        self.outcome
    }

    pub fn result(&self) -> &ToolResult {
        &self.result
    }
}

pub trait EffectExecutor {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError>;

    fn cancel(
        &mut self,
        request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeProgress {
    Terminal(TurnTerminalState),
    ProviderRetryPending {
        attempt_id: ModelAttemptId,
        advice: ProviderRetryAdvice,
    },
    ProviderContinuationPending {
        checkpoint_attempt_id: ModelAttemptId,
    },
    ApprovalPending {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        approval_id: ApprovalId,
        intent_digest: IntentDigest,
    },
    UserInteractionPending {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
    },
    ManagedEffectPrepared {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum RuntimeStep {
    Blocked(RuntimeProgress),
    ProviderDispatch {
        attempt_id: ModelAttemptId,
        request: ProviderRequest,
    },
    EffectDispatch(Box<EffectDispatch>),
    ParallelEffectDispatch(Vec<EffectDispatch>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedContextCompaction {
    attempt_id: ModelAttemptId,
    covered_ledger_entries: u64,
}

impl PreparedContextCompaction {
    pub fn attempt_id(&self) -> &ModelAttemptId {
        &self.attempt_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeDriverError {
    Reducer(ReducerError),
    Context(ContextError),
    Port {
        boundary: &'static str,
        source: RuntimePortError,
    },
    ContextCompactionTerminal(ProviderTerminal),
    ResponseRejected(ResponseRejection),
    InvalidProviderSequence(&'static str),
    PlannerIdentityMismatch,
    PlannerNonCanonicalIntent,
    DispatchIdentityMismatch,
    HandlerEffectMismatch,
    UserInteractionIdentityMismatch,
    DispatchReceiptLost,
    ApprovalRequiresHandoff {
        approval_id: ApprovalId,
        intent_digest: IntentDigest,
    },
    ManagedEffectRequiresHandoff {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
    },
    UserInteractionRequiresHandoff {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
    },
    ContextCompactionUnavailable,
    RecoveryCannotAdvance,
    TurnGuidanceRejected(&'static str),
    TurnGuidancePending,
}

impl fmt::Display for RuntimeDriverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reducer(error) => {
                write!(formatter, "Runtime reducer rejected a transition: {error}")
            }
            Self::Context(error) => {
                write!(formatter, "Runtime context compilation failed: {error}")
            }
            Self::Port { boundary, source } => {
                write!(formatter, "Runtime {boundary} port failed: {source}")
            }
            Self::ContextCompactionTerminal(_) => {
                write!(
                    formatter,
                    "Provider context compaction did not complete a usable summary"
                )
            }
            Self::ResponseRejected(ResponseRejection::ReplayCapacityExceeded {
                actual_bytes,
                limit_bytes,
            }) => write!(
                formatter,
                "Provider response replay footprint is {actual_bytes} bytes; local capacity is {limit_bytes} bytes"
            ),
            Self::ResponseRejected(ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes,
                limit_bytes,
            }) => write!(
                formatter,
                "Provider assistant text item is {actual_bytes} bytes; local item capacity is {limit_bytes} bytes"
            ),
            Self::ResponseRejected(ResponseRejection::ToolArgumentsCapacityExceeded {
                actual_bytes,
                limit_bytes,
            }) => write!(
                formatter,
                "Tool arguments for one call total {actual_bytes} bytes. The local limit is {limit_bytes} bytes."
            ),
            Self::InvalidProviderSequence(detail) => {
                write!(formatter, "invalid Provider lifecycle sequence: {detail}")
            }
            Self::PlannerIdentityMismatch => {
                write!(formatter, "Tool planner changed the accepted call identity")
            }
            Self::PlannerNonCanonicalIntent => {
                write!(
                    formatter,
                    "Tool planner returned a non-canonical ToolIntent"
                )
            }
            Self::DispatchIdentityMismatch => {
                write!(
                    formatter,
                    "dispatch completion does not match durable Runtime state"
                )
            }
            Self::HandlerEffectMismatch => {
                write!(
                    formatter,
                    "Tool handler returned a different effect identity"
                )
            }
            Self::UserInteractionIdentityMismatch => {
                write!(
                    formatter,
                    "response does not match a pending user interaction"
                )
            }
            Self::DispatchReceiptLost => write!(
                formatter,
                "effect start was already committed; recovery must classify it without redispatch"
            ),
            Self::ApprovalRequiresHandoff {
                approval_id,
                intent_digest,
            } => write!(
                formatter,
                "approval {} for intent {} requires an external decision",
                approval_id.as_str(),
                intent_digest.as_str()
            ),
            Self::ManagedEffectRequiresHandoff {
                attempt_id,
                tool_call_id,
            } => write!(
                formatter,
                "managed effect for attempt {} Tool call {} requires the managed mutation handoff",
                attempt_id.as_str(),
                tool_call_id.as_str()
            ),
            Self::UserInteractionRequiresHandoff {
                attempt_id,
                tool_call_id,
                intent_digest,
            } => write!(
                formatter,
                "user interaction for attempt {}, Tool call {}, intent {} requires a response",
                attempt_id.as_str(),
                tool_call_id.as_str(),
                intent_digest.as_str()
            ),
            Self::ContextCompactionUnavailable => {
                write!(
                    formatter,
                    "context has no stable older Turn or settled active Tool cycle to compact"
                )
            }
            Self::RecoveryCannotAdvance => {
                write!(
                    formatter,
                    "durable Runtime state requires a later recovery policy"
                )
            }
            Self::TurnGuidanceRejected(reason) => {
                write!(formatter, "Turn guidance was rejected: {reason}")
            }
            Self::TurnGuidancePending => {
                write!(formatter, "one Turn guidance message is already pending")
            }
        }
    }
}

fn is_batchable_independent_read(planner: &dyn ToolPlanner, intent: &ToolIntent) -> bool {
    planner.is_independent_read(intent)
        && intent.effects().len() == 1
        && !is_builtin_user_interaction_intent(intent)
        && intent.normalized_operation() != crate::MANAGED_MUTATION_OPERATION_NAME_V1
}

impl RuntimeProgress {
    fn into_terminal(self) -> Result<TurnTerminalState, RuntimeDriverError> {
        match self {
            Self::Terminal(terminal) => Ok(terminal),
            Self::ProviderRetryPending { .. } | Self::ProviderContinuationPending { .. } => {
                Err(RuntimeDriverError::RecoveryCannotAdvance)
            }
            Self::ApprovalPending {
                approval_id,
                intent_digest,
                ..
            } => Err(RuntimeDriverError::ApprovalRequiresHandoff {
                approval_id,
                intent_digest,
            }),
            Self::ManagedEffectPrepared {
                attempt_id,
                tool_call_id,
            } => Err(RuntimeDriverError::ManagedEffectRequiresHandoff {
                attempt_id,
                tool_call_id,
            }),
            Self::UserInteractionPending {
                attempt_id,
                tool_call_id,
                intent_digest,
            } => Err(RuntimeDriverError::UserInteractionRequiresHandoff {
                attempt_id,
                tool_call_id,
                intent_digest,
            }),
        }
    }
}

impl Error for RuntimeDriverError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Reducer(error) => Some(error),
            Self::Context(error) => Some(error),
            Self::Port { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<ReducerError> for RuntimeDriverError {
    fn from(error: ReducerError) -> Self {
        Self::Reducer(error)
    }
}

impl From<ContextError> for RuntimeDriverError {
    fn from(error: ContextError) -> Self {
        Self::Context(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingToolCall<'a> {
    tool_call_id: ToolCallId,
    name: String,
    argument_bytes: usize,
    finalized_arguments: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingAssistantItem {
    assistant_item_id: AssistantItemId,
    text: String,
    text_bytes: usize,
    reasoning_bytes: usize,
    continuation: Option<AssistantContinuation>,
    finalized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderBatchPreflight {
    accepted_calls: Vec<FinalizedToolCall>,
    accepted_assistant_items: Vec<CommittedAssistantItem>,
    observed_assistant_items: Vec<(AssistantItemId, String)>,
    omitted_assistant_items: (usize, usize),
    response_rejection: Option<ResponseRejection>,
    continuation_offer: Option<ProviderContinuationOffer>,
    usage: Vec<ProviderUsage>,
    diagnostics: Vec<ProviderDiagnostic>,
    terminal: ProviderTerminal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTurnGuidance {
    command_id: CommandId,
    turn_id: TurnId,
    text: String,
    consumption: Option<InputConsumption>,
}

impl PendingTurnGuidance {
    pub fn command_id(&self) -> &CommandId {
        &self.command_id
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn consumption(&self) -> Option<&InputConsumption> {
        self.consumption.as_ref()
    }
}

#[derive(Debug, Default)]
pub struct RuntimeDriver {
    context_compiler: ContextCompiler,
    pending_guidance: Option<PendingTurnGuidance>,
}

fn ledger_entry_attempt_id(entry: &SemanticLedgerEntry) -> Option<&ModelAttemptId> {
    match entry {
        SemanticLedgerEntry::ProviderResponseRejectionRecorded { attempt_id, .. }
        | SemanticLedgerEntry::ProviderOutputObserved { attempt_id, .. }
        | SemanticLedgerEntry::FinalAssistantItemCommitted { attempt_id, .. }
        | SemanticLedgerEntry::CanonicalToolIntentRecorded { attempt_id, .. }
        | SemanticLedgerEntry::ToolProposalRejected { attempt_id, .. }
        | SemanticLedgerEntry::ApprovalResolved { attempt_id, .. }
        | SemanticLedgerEntry::CanonicalToolOutcomeCommitted { attempt_id, .. } => Some(attempt_id),
        SemanticLedgerEntry::UserInputAccepted { .. }
        | SemanticLedgerEntry::ContextSummaryCommitted { .. }
        | SemanticLedgerEntry::ReviewStarted { .. }
        | SemanticLedgerEntry::ReviewOutcomeCommitted { .. }
        | SemanticLedgerEntry::LocalShellStarted { .. }
        | SemanticLedgerEntry::LocalShellOutcomeCommitted { .. } => None,
    }
}

const CONTEXT_COMPACTION_PROMPT: &str = "Create a compact continuation summary of the conversation above. Preserve the user's goals, constraints, decisions, implementation state, changed files, verification results, unresolved work, uncertainty, and OutcomeUnknown facts. Attribute suggestions to their sources and keep them separate from user decisions. Return only the summary.";

impl RuntimeDriver {
    pub fn with_context_compiler(context_compiler: ContextCompiler) -> Self {
        Self {
            context_compiler,
            pending_guidance: None,
        }
    }

    pub fn take_pending_turn_guidance(&mut self) -> Option<PendingTurnGuidance> {
        self.pending_guidance.take()
    }

    pub fn restore_pending_turn_guidance(&mut self, guidance: PendingTurnGuidance) {
        debug_assert!(self.pending_guidance.is_none());
        self.pending_guidance = Some(guidance);
    }

    pub fn has_pending_turn_guidance(&self) -> bool {
        self.pending_guidance.is_some()
    }

    pub fn pending_turn_guidance(&self) -> Option<&PendingTurnGuidance> {
        self.pending_guidance.as_ref()
    }

    pub fn admit_turn_guidance(
        &mut self,
        journal: &dyn RuntimeJournal,
        command_id: CommandId,
        turn_id: TurnId,
        text: String,
    ) -> Result<(), RuntimeDriverError> {
        self.admit_turn_guidance_with_consumption(journal, command_id, turn_id, text, None)
    }

    pub fn admit_turn_guidance_with_consumption(
        &mut self,
        journal: &dyn RuntimeJournal,
        command_id: CommandId,
        turn_id: TurnId,
        text: String,
        consumption: Option<InputConsumption>,
    ) -> Result<(), RuntimeDriverError> {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "guidance text is empty",
            ));
        }
        if self.pending_guidance.is_some() {
            return Err(RuntimeDriverError::TurnGuidancePending);
        }
        let turn = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::TurnGuidanceRejected("no active Turn"))?;
        if turn.id() != &turn_id {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "the request targets a different Turn",
            ));
        }
        if turn.is_review() {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "review Turns do not accept guidance",
            ));
        }
        if turn.lifecycle() != crate::TurnLifecycle::Active {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "the Turn is no longer at an active scheduling boundary",
            ));
        }
        let attempt = turn
            .attempts()
            .last()
            .ok_or(RuntimeDriverError::TurnGuidanceRejected(
                "the Turn has no model attempt",
            ))?;
        if attempt.tool_calls().iter().any(|tool| {
            tool.approval()
                .is_some_and(|approval| approval.decision().is_none())
        }) {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "a Tool approval is pending",
            ));
        }
        if attempt.tool_calls().iter().any(|tool| {
            tool.intent()
                .is_some_and(is_builtin_user_interaction_intent)
                && tool.committed_outcome().is_none()
                && tool.effects().last().is_some_and(|effect| {
                    matches!(
                        effect.phase(),
                        ToolEffectPhase::Prepared
                            | ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
                    )
                })
        }) {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "a user question is pending",
            ));
        }
        if turn
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .any(crate::ToolCallState::has_unknown_effect_outcome)
            || turn.attempts().iter().any(|attempt| {
                attempt.outcome() == Some(crate::ModelAttemptOutcome::OutcomeUnknown)
            })
        {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "the Turn has an unresolved unknown outcome",
            ));
        }
        self.pending_guidance = Some(PendingTurnGuidance {
            command_id,
            turn_id,
            text,
            consumption,
        });
        Ok(())
    }

    pub fn set_context_input_sample(&mut self, sample: Option<crate::ContextInputSample>) {
        self.context_compiler.set_input_sample(sample);
    }

    pub fn context_budget_bytes(&self) -> usize {
        self.context_compiler.budget_bytes()
    }

    fn next_context_epoch(
        journal: &dyn RuntimeJournal,
    ) -> Result<ContextEpoch, RuntimeDriverError> {
        journal
            .projection()
            .context_epoch()
            .0
            .checked_add(1)
            .map(ContextEpoch)
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)
    }

    pub fn compact_context(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        covered_ledger_entries: u64,
        text: impl Into<String>,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let next_epoch = Self::next_context_epoch(journal)?;
        let summary = ContextSummary::new(next_epoch, covered_ledger_entries, text)?;
        self.commit_context_summary(journal, ids, summary)
    }

    fn commit_context_summary(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        summary: ContextSummary,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        self.commit_action(
            journal,
            ids,
            ReducerAction::CompactContext {
                summary: summary.clone(),
            },
            vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
        )
    }

    fn record_failed_context_compaction(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        prepared: &PreparedContextCompaction,
        rejection: ContextCompactionRejection,
        preflight: &ProviderBatchPreflight,
        elapsed_millis: Option<u64>,
    ) -> Result<(), RuntimeDriverError> {
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordFailedContextCompaction {
                attempt_id: prepared.attempt_id.clone(),
                models: preflight.terminal.models().cloned(),
                rejection,
                usage: preflight.usage.clone(),
                elapsed_millis,
            },
            Vec::new(),
        )?;
        Ok(())
    }

    pub fn prepare_context_compaction(
        &mut self,
        journal: &dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        focus: Option<&str>,
    ) -> Result<(PreparedContextCompaction, ProviderRequest), RuntimeDriverError> {
        self.prepare_context_compaction_with_input(journal, ids, focus, None)
    }

    /// Include a pending new Turn's images in the retained context budget.
    /// Its contents stay out of the summary request.
    pub fn prepare_context_compaction_with_input(
        &mut self,
        journal: &dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        focus: Option<&str>,
        prospective_input: Option<&UserInput>,
    ) -> Result<(PreparedContextCompaction, ProviderRequest), RuntimeDriverError> {
        let boundaries = self.compaction_boundaries(journal, prospective_input)?;
        let mut prompt = CONTEXT_COMPACTION_PROMPT.to_owned();
        if let Some(focus) = focus.filter(|focus| !focus.trim().is_empty()) {
            prompt.push_str("\nFocus: ");
            prompt.push_str(focus.trim());
        }

        let mut budget_error = None;
        let mut selected = None;
        for covered_prefix in boundaries.into_iter().rev() {
            match self.context_compiler.compile_for_compaction(
                journal.projection().context_epoch(),
                &journal.ledger()[..covered_prefix],
                prompt.clone(),
                journal.inherited_session_ends(),
            ) {
                Ok(context) => {
                    selected = Some((covered_prefix, context));
                    break;
                }
                Err(
                    error @ (ContextError::BudgetExceeded { .. }
                    | ContextError::TokenBudgetExceeded { .. }
                    | ContextError::ImageBudgetExceeded { .. }),
                ) => {
                    budget_error.get_or_insert(error);
                }
                Err(error) => return Err(error.into()),
            }
        }
        let (covered_prefix, context) = match selected {
            Some(selected) => selected,
            None => {
                // The covered boundary always contributes a candidate; if none
                // was selected, every candidate returned a budget error.
                return Err(RuntimeDriverError::Context(budget_error.expect(
                    "at least one compaction candidate returned a budget error",
                )));
            }
        };
        crate::context::check_retained_images(
            journal.ledger(),
            covered_prefix,
            journal.inherited_session_ends(),
            prospective_input,
        )?;
        let covered_ledger_entries =
            u64::try_from(covered_prefix).map_err(|_| RuntimeDriverError::RecoveryCannotAdvance)?;
        let attempt_id = self.next_attempt_id(ids)?;
        let prepared = PreparedContextCompaction {
            attempt_id: attempt_id.clone(),
            covered_ledger_entries,
        };
        Ok((
            prepared,
            ProviderRequest::Start {
                attempt_id,
                context,
            },
        ))
    }

    fn compaction_boundaries(
        &self,
        journal: &dyn RuntimeJournal,
        prospective_input: Option<&UserInput>,
    ) -> Result<Vec<usize>, RuntimeDriverError> {
        use RuntimeDriverError::ContextCompactionUnavailable as Unavailable;
        use std::collections::{HashMap, hash_map::Entry};

        let turn = journal.projection().current_turn().ok_or(Unavailable)?;
        let latest_settled = turn.latest_tool_cycle_is_settled();
        if turn.terminal().is_none()
            && !(turn.lifecycle() == crate::TurnLifecycle::Active && latest_settled)
        {
            return Err(Unavailable);
        }

        let ledger = journal.ledger();
        let inherited = journal.inherited_session_ends();
        let previous = usize::try_from(journal.projection().compacted_ledger_entries())
            .map_err(|_| Unavailable)?;
        // The summary is appended after the entries it covers. A prefix ending
        // at its index would replay the original inputs and attachments.
        let latest_summary = ledger.iter().rposition(|entry| {
            matches!(entry, SemanticLedgerEntry::ContextSummaryCommitted { .. })
        });
        let mut floor = previous.max(latest_summary.unwrap_or(0));

        // An attempt starts with its first ledger entry, which can carry native
        // continuation data. A fork can reuse an ancestor's attempt IDs.
        let mut starts = HashMap::new();
        let mut boundaries = Vec::new();
        for (index, entry) in ledger.iter().enumerate().skip(previous) {
            let Some(id) = ledger_entry_attempt_id(entry) else {
                continue;
            };
            let session = inherited.partition_point(|end| *end <= index);
            if let Entry::Vacant(start) = starts.entry((session, id)) {
                start.insert(index);
                boundaries.push(index);
            }
        }
        let local_start =
            |attempt: &ModelAttemptState| starts.get(&(inherited.len(), attempt.id())).copied();
        let covered = if latest_settled {
            // The active Turn reprojects its request and keeps the entire
            // settled batch, even when only the request precedes that batch.
            turn.attempts()
                .last()
                .and_then(local_start)
                .ok_or(Unavailable)?
        } else {
            let mut inputs = ledger
                .iter()
                .enumerate()
                .skip(journal.inherited_ledger_entries())
                .filter_map(|(index, entry)| match entry {
                    SemanticLedgerEntry::UserInputAccepted { turn_id, .. } => {
                        Some((index, turn_id))
                    }
                    _ => None,
                });
            let (latest_input, _) = inputs.next_back().ok_or(Unavailable)?;
            let request = inputs
                .find(|(_, id)| *id == turn.id())
                .map_or(latest_input, |(index, _)| index);
            let mut batches = turn
                .attempts()
                .iter()
                .filter(|a| a.is_settled_tool_cycle())
                .filter_map(local_start);
            if turn.terminal() != Some(TurnTerminalState::Committed) {
                // A continuation can fail after accepting guidance. The last
                // tool batch still belongs with its results and that guidance.
                turn.attempts()
                    .iter()
                    .rfind(|attempt| !attempt.tool_calls().is_empty())
                    .and_then(local_start)
                    .map_or(latest_input, |batch| latest_input.min(batch))
            } else if let (Some(first), Some(last)) = (batches.next(), batches.next_back()) {
                // Prefer the whole Turn or, within a Turn, the latest guidance.
                // Only split a committed Turn when the retained suffix alone
                // would exhaust the budget, or no earlier cut is available.
                let preferred = if request > floor {
                    request
                } else {
                    floor = floor.max(first);
                    latest_input
                };
                // The pending tail is measured by content only. Its Turn ID is
                // neither projected nor sent when compiling a session tail.
                if preferred > floor
                    && preferred < last
                    && self.retained_context_fits(
                        journal,
                        preferred,
                        prospective_input.map(|input| (turn.id(), input)),
                    )?
                {
                    preferred
                } else {
                    // Even a smaller candidate must cover a complete batch.
                    floor = floor.max(first);
                    last
                }
            } else {
                request
            }
        };
        if covered <= floor {
            return Err(Unavailable);
        }

        boundaries.retain(|&index| index > floor && index < covered);
        boundaries.push(covered);
        Ok(boundaries)
    }

    fn retained_context_fits(
        &self,
        journal: &dyn RuntimeJournal,
        covered: usize,
        prospective_turn: Option<(&TurnId, &UserInput)>,
    ) -> Result<bool, RuntimeDriverError> {
        // Measure the suffix and mandatory summary metadata locally. The body
        // is unknown until dispatch, so its real size is checked at completion.
        let summary = ContextSummary::new(Self::next_context_epoch(journal)?, covered as u64, "")?;
        match self.compile_after_compaction(journal, &summary, prospective_turn) {
            Ok(_) => Ok(true),
            Err(
                ContextError::BudgetExceeded { .. }
                | ContextError::TokenBudgetExceeded { .. }
                | ContextError::ImageBudgetExceeded { .. },
            ) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn complete_context_compaction(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        prepared: PreparedContextCompaction,
        completion: Result<Vec<ProviderEvent>, RuntimePortError>,
        prospective_turn: Option<(&TurnId, &UserInput)>,
        elapsed_millis: Option<u64>,
    ) -> Result<Vec<ProviderUsage>, RuntimeDriverError> {
        let events = completion.map_err(|source| RuntimeDriverError::Port {
            boundary: "Provider context compaction",
            source,
        })?;
        let preflight = self.preflight_provider_events(&prepared.attempt_id, &events)?;
        if let Some(rejection) = preflight.response_rejection {
            self.record_failed_context_compaction(
                journal,
                ids,
                &prepared,
                ContextCompactionRejection::ResponseRejected(rejection),
                &preflight,
                elapsed_millis,
            )?;
            return Err(RuntimeDriverError::ResponseRejected(rejection));
        }
        // Compaction is a separate purpose and cannot automatically continue a hop.
        if preflight.continuation_offer.is_some()
            || preflight.terminal.outcome() != crate::ModelAttemptOutcome::Completed
        {
            self.record_failed_context_compaction(
                journal,
                ids,
                &prepared,
                ContextCompactionRejection::AbnormalTerminal,
                &preflight,
                elapsed_millis,
            )?;
            return Err(RuntimeDriverError::ContextCompactionTerminal(
                preflight.terminal,
            ));
        }
        if !preflight.accepted_calls.is_empty() {
            self.record_failed_context_compaction(
                journal,
                ids,
                &prepared,
                ContextCompactionRejection::ToolCallsProposed,
                &preflight,
                elapsed_millis,
            )?;
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "context compaction proposed Tool calls",
            ));
        }
        if preflight
            .accepted_assistant_items
            .iter()
            .all(|item| item.text().trim().is_empty())
        {
            self.record_failed_context_compaction(
                journal,
                ids,
                &prepared,
                ContextCompactionRejection::EmptySummary,
                &preflight,
                elapsed_millis,
            )?;
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "context compaction returned no non-empty Assistant text",
            ));
        }

        let summary_text = preflight
            .accepted_assistant_items
            .iter()
            .filter_map(|item| (!item.text().trim().is_empty()).then_some(item.text()))
            .collect::<Vec<_>>()
            .join("\n\n");
        let next_epoch = Self::next_context_epoch(journal)?;
        let summary =
            match ContextSummary::new(next_epoch, prepared.covered_ledger_entries, summary_text) {
                Ok(summary) => summary,
                Err(error @ ContextError::FragmentTooLarge { .. }) => {
                    self.record_failed_context_compaction(
                        journal,
                        ids,
                        &prepared,
                        ContextCompactionRejection::SummaryTooLarge,
                        &preflight,
                        elapsed_millis,
                    )?;
                    return Err(error.into());
                }
                Err(error) => return Err(error.into()),
            }
            .with_compaction_metrics(preflight.usage.clone(), elapsed_millis)
            .with_diagnostics(preflight.diagnostics.clone());
        match self.compile_after_compaction(journal, &summary, prospective_turn) {
            Ok(_) => {}
            Err(
                error @ (ContextError::BudgetExceeded { .. }
                | ContextError::TokenBudgetExceeded { .. }
                | ContextError::ImageBudgetExceeded { .. }),
            ) => {
                self.record_failed_context_compaction(
                    journal,
                    ids,
                    &prepared,
                    ContextCompactionRejection::CandidateContextBudgetExceeded,
                    &preflight,
                    elapsed_millis,
                )?;
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        }
        let summary = match preflight.terminal.models() {
            Some(models) => summary.with_request_models(prepared.attempt_id, models.clone()),
            None => summary,
        };
        self.commit_context_summary(journal, ids, summary)?;
        Ok(preflight.usage)
    }

    fn compile_after_compaction(
        &self,
        journal: &dyn RuntimeJournal,
        summary: &ContextSummary,
        prospective_turn: Option<(&TurnId, &UserInput)>,
    ) -> Result<CompiledContext, ContextError> {
        let mut candidate = journal.ledger().to_vec();
        candidate.push(SemanticLedgerEntry::ContextSummaryCommitted {
            summary: summary.clone(),
        });
        match prospective_turn {
            Some((turn_id, input)) => {
                let tail = SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn_id.clone(),
                    source: TurnInputSource::User,
                    input: input.text.clone(),
                    attachments: input.attachments.clone(),
                };
                self.context_compiler.compile_with_session_tail(
                    summary.context_epoch(),
                    &candidate,
                    &tail,
                    journal.inherited_session_ends(),
                )
            }
            None => {
                if let Some(guidance) = self.pending_guidance.as_ref().filter(|guidance| {
                    journal.projection().current_turn().is_some_and(|turn| {
                        turn.lifecycle() == crate::TurnLifecycle::Active
                            && turn.id() == guidance.turn_id()
                            && !turn.is_review()
                    })
                }) {
                    let tail = SemanticLedgerEntry::UserInputAccepted {
                        turn_id: guidance.turn_id().clone(),
                        source: TurnInputSource::User,
                        input: guidance.text().to_owned(),
                        attachments: Vec::new(),
                    };
                    self.context_compiler.compile_with_turn_tail(
                        summary.context_epoch(),
                        &candidate,
                        guidance.turn_id(),
                        &tail,
                        journal.inherited_session_ends(),
                    )
                } else {
                    self.context_compiler.compile_in_session(
                        summary.context_epoch(),
                        &candidate,
                        journal.inherited_session_ends(),
                    )
                }
            }
        }
    }

    pub fn resume_compacted_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.advance_turn_step(journal, planner, authorizer, approval, ids)
    }

    pub fn fail_active_turn(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        self.commit_action(
            journal,
            ids,
            ReducerAction::FailTurn { reason: None },
            Vec::new(),
        )
    }

    /// Record the one automatic Provider retry allowed for the current Turn.
    pub fn schedule_provider_retry(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
        retry_at_unix_ms: u64,
    ) -> Result<(), RuntimeDriverError> {
        self.commit_action(
            journal,
            ids,
            ReducerAction::ScheduleProviderRetry {
                attempt_id,
                retry_at_unix_ms,
            },
            Vec::new(),
        )?;
        Ok(())
    }

    /// Start a new attempt after the owner has completed the scheduled wait.
    pub fn resume_provider_retry(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let ready = journal.projection().current_turn().is_some_and(|turn| {
            turn.lifecycle() == crate::TurnLifecycle::Active
                && turn.retry_failure(&attempt_id).is_some()
                && turn.attempts().last().is_some_and(|attempt| {
                    attempt.id() == &attempt_id && attempt.retry_at_unix_ms().is_some()
                })
        });
        if !ready {
            return Err(RuntimeDriverError::RecoveryCannotAdvance);
        }
        let selected_checkpoint_attempt_id = journal
            .projection()
            .current_attempt()
            .and_then(ModelAttemptState::selected_checkpoint_attempt_id)
            .cloned();
        if let Some(step) = self.promote_pending_turn_guidance(journal, ids)? {
            return Ok(step);
        }
        if let Some(checkpoint_attempt_id) = selected_checkpoint_attempt_id {
            return self.start_native_continuation(journal, ids, checkpoint_attempt_id);
        }
        let context = self.context_compiler.compile_in_session(
            journal.projection().context_epoch(),
            journal.ledger(),
            journal.inherited_session_ends(),
        )?;
        let next_attempt_id = self.next_attempt_id(ids)?;
        self.commit_action(
            journal,
            ids,
            ReducerAction::StartModelAttempt {
                attempt_id: next_attempt_id.clone(),
            },
            Vec::new(),
        )?;
        Ok(RuntimeStep::ProviderDispatch {
            attempt_id: next_attempt_id.clone(),
            request: ProviderRequest::Continue {
                attempt_id: next_attempt_id,
                context,
            },
        })
    }

    /// Continue a confirmed hop after the owner has processed pending events.
    pub fn resume_provider_continuation(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        checkpoint_attempt_id: ModelAttemptId,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let ready = journal.projection().current_turn().is_some_and(|turn| {
            turn.lifecycle() == crate::TurnLifecycle::Active
                && turn.attempts().last().is_some_and(|attempt| {
                    attempt.id() == &checkpoint_attempt_id && attempt.continuation_offer().is_some()
                })
        });
        if !ready {
            return Err(RuntimeDriverError::RecoveryCannotAdvance);
        }
        if let Some(step) = self.promote_pending_turn_guidance(journal, ids)? {
            return Ok(step);
        }
        self.start_native_continuation(journal, ids, checkpoint_attempt_id)
    }

    fn start_native_continuation(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        checkpoint_attempt_id: ModelAttemptId,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let (original_input, checkpoints) = journal
            .projection()
            .current_turn()
            .and_then(|turn| turn.continuation_chain(&checkpoint_attempt_id))
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        let attempt_id = self.next_attempt_id(ids)?;
        self.commit_action(
            journal,
            ids,
            ReducerAction::StartNativeContinuation {
                attempt_id: attempt_id.clone(),
                checkpoint_attempt_id,
            },
            Vec::new(),
        )?;
        Ok(RuntimeStep::ProviderDispatch {
            attempt_id: attempt_id.clone(),
            request: ProviderRequest::NativeContinuation {
                attempt_id,
                original_input,
                checkpoints,
            },
        })
    }

    /// End an offered continuation without changing the completed hop.
    pub fn finish_provider_continuation(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let turn = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        let attempt = turn
            .attempts()
            .last()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        if attempt.continuation_offer().is_none()
            || attempt.outcome() != Some(crate::ModelAttemptOutcome::Incomplete)
            || !attempt.transport_ended()
        {
            return Err(RuntimeDriverError::RecoveryCannotAdvance);
        }
        match turn.lifecycle() {
            crate::TurnLifecycle::Active => {
                self.fail_active_turn(journal, ids)?;
                Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                    TurnTerminalState::Failed,
                )))
            }
            crate::TurnLifecycle::Interrupting => self
                .settle_interrupt(journal, None, None, ids)
                .map(RuntimeProgress::Terminal)
                .map(RuntimeStep::Blocked),
            _ => Err(RuntimeDriverError::RecoveryCannotAdvance),
        }
    }

    /// End a retry wait without changing the failed attempt's observation.
    pub fn finish_provider_retry(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let turn = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        let attempt = turn
            .attempts()
            .last()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        if turn.retry_failure(attempt.id()).is_none() {
            return Err(RuntimeDriverError::RecoveryCannotAdvance);
        }
        match turn.lifecycle() {
            crate::TurnLifecycle::Active => {
                self.fail_active_turn(journal, ids)?;
                Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                    TurnTerminalState::Failed,
                )))
            }
            crate::TurnLifecycle::Interrupting => self
                .settle_interrupt(journal, None, None, ids)
                .map(RuntimeProgress::Terminal)
                .map(RuntimeStep::Blocked),
            _ => Err(RuntimeDriverError::RecoveryCannotAdvance),
        }
    }

    pub fn request_turn_interrupt(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        self.commit_action(
            journal,
            ids,
            ReducerAction::RequestTurnInterrupt,
            Vec::new(),
        )
    }

    /// Settle a request still held by the owner before any Provider dispatch.
    /// The caller must not use this after handing the request to a Provider.
    pub fn cancel_undispatched_provider_dispatch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let active = journal.projection().current_turn().is_some_and(|turn| {
            turn.lifecycle() == crate::TurnLifecycle::Interrupting
                && turn.attempts().last().is_some_and(|attempt| {
                    attempt.id() == &attempt_id
                        && !attempt.transport_ended()
                        && attempt.outcome().is_none()
                        && attempt.terminal_detail().is_none()
                })
        });
        if !active {
            return Err(RuntimeDriverError::DispatchIdentityMismatch);
        }
        let terminal = ProviderTerminal::not_dispatched();
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordProviderTerminalDetail {
                attempt_id: attempt_id.clone(),
                terminal: terminal.clone(),
            },
            Vec::new(),
        )?;
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordModelAttemptTerminal {
                attempt_id,
                outcome: terminal.outcome(),
            },
            Vec::new(),
        )?;
        self.settle_interrupt(journal, None, None, ids)
            .map(RuntimeProgress::Terminal)
            .map(RuntimeStep::Blocked)
    }

    pub fn interrupt_turn(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
    ) -> Result<TurnTerminalState, RuntimeDriverError> {
        match journal
            .projection()
            .current_turn()
            .map(|turn| turn.lifecycle())
        {
            Some(crate::TurnLifecycle::Active) => {
                self.request_turn_interrupt(journal, ids)?;
            }
            Some(crate::TurnLifecycle::Interrupting) => {}
            Some(crate::TurnLifecycle::Committing)
            | Some(crate::TurnLifecycle::Terminal(_))
            | None => {
                self.request_turn_interrupt(journal, ids)?;
            }
        }
        self.settle_interrupt(journal, Some(provider), Some(executor), ids)
    }

    fn settle_interrupt(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        mut provider: Option<&mut dyn ProviderPort>,
        mut executor: Option<&mut dyn EffectExecutor>,
        ids: &mut dyn RuntimeIds,
    ) -> Result<TurnTerminalState, RuntimeDriverError> {
        let attempt = journal.projection().current_attempt().cloned();
        if let Some(attempt) = attempt
            && (!attempt.transport_ended() || attempt.outcome().is_none())
        {
            let terminal = if attempt.outcome().is_none() {
                attempt.terminal_detail().cloned().or_else(|| {
                    let cancellation = provider
                        .as_mut()
                        .map(|provider| provider.cancel(attempt.id()))
                        .and_then(Result::ok)
                        .unwrap_or(ProviderCancellationOutcome::OutcomeUnknown);
                    Some(match cancellation {
                        ProviderCancellationOutcome::ProviderConfirmedCancelled => {
                            ProviderTerminal::provider_confirmed_cancelled()
                        }
                        ProviderCancellationOutcome::LocalTransportAborted => {
                            ProviderTerminal::local_transport_abort()
                        }
                        ProviderCancellationOutcome::OutcomeUnknown => {
                            ProviderTerminal::unconfirmed_cancellation()
                        }
                    })
                })
            } else {
                None
            };
            if attempt.terminal_detail().is_none()
                && let Some(terminal) = &terminal
            {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::RecordProviderTerminalDetail {
                        attempt_id: attempt.id().clone(),
                        terminal: terminal.clone(),
                    },
                    Vec::new(),
                )?;
            }
            let not_dispatched = matches!(
                terminal
                    .as_ref()
                    .or_else(|| attempt.terminal_detail())
                    .and_then(ProviderTerminal::cause),
                Some(crate::ProviderTerminalCause::NotDispatched)
            );
            if !attempt.transport_ended() && !not_dispatched {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::RecordProviderTransportEnded {
                        attempt_id: attempt.id().clone(),
                    },
                    Vec::new(),
                )?;
            }
            if let Some(terminal) = terminal {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::RecordModelAttemptTerminal {
                        attempt_id: attempt.id().clone(),
                        outcome: terminal.outcome(),
                    },
                    Vec::new(),
                )?;
            }
        }

        let turn_id = self.current_turn_id(journal)?;
        let unplanned_proposals: Vec<(ModelAttemptId, ToolCallId)> = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?
            .attempts()
            .iter()
            .flat_map(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .filter(|tool_call| {
                        tool_call.intent().is_none()
                            && tool_call.committed_outcome().is_none()
                            && tool_call.effects().is_empty()
                    })
                    .map(|tool_call| (attempt.id().clone(), tool_call.tool_call_id().clone()))
            })
            .collect();
        for (attempt_id, tool_call_id) in unplanned_proposals {
            self.commit_tool_proposal_rejection(
                journal,
                ids,
                &attempt_id,
                &tool_call_id,
                "interrupted before tool intent was recorded".to_owned(),
            )?;
        }
        let candidates: Vec<(
            ModelAttemptId,
            ToolIntent,
            Vec<crate::ToolEffectState>,
            bool,
        )> = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?
            .attempts()
            .iter()
            .flat_map(|attempt| {
                attempt.tool_calls().iter().filter_map(|tool_call| {
                    if tool_call.committed_outcome().is_some() {
                        return None;
                    }
                    Some((
                        attempt.id().clone(),
                        tool_call.intent()?.clone(),
                        tool_call.effects().to_vec(),
                        tool_call.authorization() == Some(AuthorizationDecision::Denied)
                            || tool_call
                                .approval()
                                .and_then(|approval| approval.decision())
                                == Some(ApprovalDecision::Deny),
                    ))
                })
            })
            .collect();
        for (attempt_id, intent, effects, denied) in candidates {
            if denied {
                self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                continue;
            }
            match effects.last() {
                Some(effect) if effect.phase() == ToolEffectPhase::Started => {
                    let planned = intent
                        .effects()
                        .iter()
                        .find(|planned| planned.effect_id() == effect.effect_id())
                        .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?
                        .clone();
                    let observed = executor
                        .as_mut()
                        .map(|executor| {
                            executor.cancel(EffectCancellationRequest::new(
                                attempt_id.clone(),
                                intent.clone(),
                                planned.clone(),
                            ))
                        })
                        .and_then(Result::ok)
                        .unwrap_or(EffectOutcome::OutcomeUnknown);
                    let outcome = if matches!(
                        planned.recovery(),
                        EffectRecovery::ReconcileBeforeRetry | EffectRecovery::ManualRecovery
                    ) && observed == EffectOutcome::TimedOut
                    {
                        EffectOutcome::OutcomeUnknown
                    } else {
                        observed
                    };
                    self.commit_action(
                        journal,
                        ids,
                        ReducerAction::RecordToolEffectOutcome {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: intent.tool_call_id().clone(),
                            intent_digest: intent.digest().clone(),
                            effect_id: planned.effect_id().clone(),
                            outcome,
                            result: None,
                        },
                        Vec::new(),
                    )?;
                    self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                }
                Some(effect) if matches!(effect.phase(), ToolEffectPhase::OutcomeRecorded(_)) => {
                    self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                }
                Some(effect) if effect.phase() == ToolEffectPhase::Prepared => {
                    self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                }
                None => {
                    self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                }
                Some(_) => {}
            }
        }

        let requires_recovery = journal.projection().current_turn().is_some_and(|turn| {
            turn.attempts().iter().any(|attempt| {
                attempt.tool_calls().iter().any(|tool_call| {
                    tool_call.has_unknown_effect_outcome()
                        || tool_call.committed_outcome().is_none()
                })
            })
        });
        if requires_recovery {
            self.commit_action(journal, ids, ReducerAction::RequireRecovery, Vec::new())?;
            Ok(TurnTerminalState::RecoveryRequired)
        } else {
            self.commit_action(journal, ids, ReducerAction::InterruptTurn, Vec::new())?;
            Ok(TurnTerminalState::Interrupted)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_turn(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        input: impl Into<UserInput>,
    ) -> Result<TurnTerminalState, RuntimeDriverError> {
        self.run_turn_until_blocked(
            journal, provider, planner, authorizer, approval, executor, ids, turn_id, input,
        )?
        .into_terminal()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_turn_until_blocked(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        input: impl Into<UserInput>,
    ) -> Result<RuntimeProgress, RuntimeDriverError> {
        let step = self.start_turn_step(journal, ids, turn_id, input)?;
        self.drive_step_sync(
            journal, provider, planner, authorizer, approval, executor, ids, step,
        )
    }

    pub fn start_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        input: impl Into<UserInput>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.start_turn_step_with_consumption(journal, ids, turn_id, input, None)
    }

    pub fn start_turn_step_with_consumption(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        input: impl Into<UserInput>,
        consumption: Option<&InputConsumption>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.start_turn_step_with_source_and_consumption(
            journal,
            ids,
            turn_id,
            input,
            TurnInputSource::User,
            consumption,
        )
    }

    /// Start an internal Goal continuation. Its accepted objective is kept
    /// with Goal provenance in the durable ledger and compiled as native input
    /// without creating a user-visible UserInput fragment.
    pub fn start_goal_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        objective: impl Into<String>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.start_turn_step_with_source_and_consumption(
            journal,
            ids,
            turn_id,
            objective.into(),
            TurnInputSource::Goal,
            None,
        )
    }

    /// Start a Turn from a durable follow-up queue row.  The queue identity is
    /// carried into the journal's StartTurn commit so a storage adapter can
    /// consume exactly that row atomically with the accepted user input.
    pub fn start_queued_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        input: impl Into<UserInput>,
        queue_id: &str,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.start_turn_step_with_source_and_consumption(
            journal,
            ids,
            turn_id,
            input,
            TurnInputSource::User,
            Some(&InputConsumption::Queue {
                queue_id: queue_id.to_owned(),
            }),
        )
    }

    fn start_turn_step_with_source_and_consumption(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        input: impl Into<UserInput>,
        source: TurnInputSource,
        consumption: Option<&InputConsumption>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        if self.pending_guidance.as_ref().is_some_and(|guidance| {
            journal
                .projection()
                .current_turn()
                .is_none_or(|turn| turn.terminal().is_some() || turn.id() != guidance.turn_id())
        }) {
            // Guidance is deliberately process-local. Once its bound Turn is
            // terminal, a later Turn must not inherit the old pending text.
            self.pending_guidance = None;
        }
        let input = input.into();
        let ledger_entry = SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source,
            input: input.text,
            attachments: input.attachments,
        };
        let context = self.context_compiler.compile_with_session_tail(
            journal.projection().context_epoch(),
            journal.ledger(),
            &ledger_entry,
            journal.inherited_session_ends(),
        )?;
        self.commit_start_turn_action(
            journal,
            ids,
            ReducerAction::StartTurn { turn_id },
            vec![ledger_entry],
            consumption,
        )?;
        let attempt_id = self.next_attempt_id(ids)?;
        self.commit_action(
            journal,
            ids,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
            Vec::new(),
        )?;
        Ok(RuntimeStep::ProviderDispatch {
            attempt_id: attempt_id.clone(),
            request: ProviderRequest::Start {
                attempt_id,
                context,
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn recover_turn(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
    ) -> Result<TurnTerminalState, RuntimeDriverError> {
        self.recover_turn_until_blocked(
            journal, provider, planner, authorizer, approval, executor, ids,
        )?
        .into_terminal()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn recover_turn_until_blocked(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeProgress, RuntimeDriverError> {
        let step = self.recover_turn_step(journal, planner, authorizer, approval, ids)?;
        self.drive_step_sync(
            journal, provider, planner, authorizer, approval, executor, ids, step,
        )
    }

    pub fn recover_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.continue_turn_step(journal, planner, authorizer, approval, ids, true)
    }

    /// Resume a live Turn after one user approval response. This shares recovery's
    /// state checks while allowing the normal independent-read batch scheduler.
    pub fn resume_turn_after_approval(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.continue_turn_step(journal, planner, authorizer, approval, ids, false)
    }

    fn continue_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        recovering: bool,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.settle_stopped_provider_request(journal, ids)?;
        if let Some(terminal) = journal
            .projection()
            .current_turn()
            .and_then(|turn| turn.terminal())
        {
            return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(terminal)));
        }
        if journal
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.lifecycle() == crate::TurnLifecycle::Committing)
        {
            self.commit_action(journal, ids, ReducerAction::CommitTurn, Vec::new())?;
            return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::Committed,
            )));
        }
        if journal
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.lifecycle() == crate::TurnLifecycle::Interrupting)
        {
            return self
                .settle_interrupt(journal, None, None, ids)
                .map(RuntimeProgress::Terminal)
                .map(RuntimeStep::Blocked);
        }
        if journal
            .projection()
            .current_attempt()
            .is_some_and(|attempt| !attempt.transport_ended() || attempt.outcome().is_none())
        {
            return self.fail_unconfirmed_provider_request(
                journal,
                ids,
                "Provider request completion was not recorded before the session stopped",
            );
        }
        if let Some(step) =
            self.advance_tool_batch(journal, planner, authorizer, approval, ids, recovering)?
        {
            return Ok(step);
        }
        let has_unknown = journal.projection().current_turn().is_some_and(|turn| {
            turn.attempts().iter().any(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .any(crate::ToolCallState::has_unknown_effect_outcome)
            })
        });
        if has_unknown {
            self.commit_action(journal, ids, ReducerAction::RequireRecovery, Vec::new())?;
            return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::RecoveryRequired,
            )));
        }
        self.advance_turn_step(journal, planner, authorizer, approval, ids)
    }

    /// Close only a stopped model request on Session open. This performs no
    /// Provider or Tool dispatch and does not reconcile unknown local effects.
    pub fn settle_stopped_provider_request(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
    ) -> Result<(), RuntimeDriverError> {
        if journal.projection().has_stopped_provider_request() {
            self.fail_unconfirmed_provider_request(
                journal,
                ids,
                "Provider request completion was not recorded before the session stopped",
            )?;
        } else if journal.projection().current_turn().is_some_and(|turn| {
            matches!(
                turn.lifecycle(),
                crate::TurnLifecycle::Active | crate::TurnLifecycle::Interrupting
            ) && turn
                .attempts()
                .last()
                .is_some_and(|attempt| turn.retry_failure(attempt.id()).is_some())
        }) {
            self.finish_provider_retry(journal, ids)?;
        } else if let Some(lifecycle) = journal
            .projection()
            .current_turn()
            .filter(|turn| {
                matches!(
                    turn.lifecycle(),
                    crate::TurnLifecycle::Active | crate::TurnLifecycle::Interrupting
                ) && turn.attempts().last().is_some_and(|attempt| {
                    attempt.transport_ended()
                        && attempt.outcome() == Some(crate::ModelAttemptOutcome::Incomplete)
                })
            })
            .map(|turn| turn.lifecycle())
        {
            match lifecycle {
                crate::TurnLifecycle::Active => {
                    self.fail_active_turn(journal, ids)?;
                }
                crate::TurnLifecycle::Interrupting => {
                    self.settle_interrupt(journal, None, None, ids)?;
                }
                _ => unreachable!("only active or interrupting Turns were selected"),
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_step_sync(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
        mut step: RuntimeStep,
    ) -> Result<RuntimeProgress, RuntimeDriverError> {
        loop {
            step = match step {
                RuntimeStep::Blocked(progress) => return Ok(progress),
                RuntimeStep::ProviderDispatch {
                    attempt_id,
                    request,
                } => {
                    let completion = provider.send(request);
                    self.complete_provider_dispatch(
                        journal, planner, authorizer, approval, ids, attempt_id, completion,
                    )?
                }
                RuntimeStep::EffectDispatch(dispatch) => {
                    let request = dispatch.request();
                    let attempt_id = request.attempt_id().clone();
                    let tool_call_id = request.intent().tool_call_id().clone();
                    let intent_digest = request.intent().digest().clone();
                    let effect_id = request.effect().effect_id().clone();
                    let completion = executor.execute(*dispatch);
                    self.complete_effect_dispatch(
                        journal,
                        planner,
                        authorizer,
                        approval,
                        ids,
                        attempt_id,
                        tool_call_id,
                        intent_digest,
                        effect_id,
                        completion,
                        Ok(None),
                    )?
                }
                RuntimeStep::ParallelEffectDispatch(dispatches) => {
                    let mut executor_error = None;
                    for dispatch in dispatches {
                        let request = dispatch.request();
                        let attempt_id = request.attempt_id().clone();
                        let tool_call_id = request.intent().tool_call_id().clone();
                        let intent_digest = request.intent().digest().clone();
                        let effect_id = request.effect().effect_id().clone();
                        let completion = executor.execute(dispatch);
                        match self.record_effect_dispatch_result(
                            journal,
                            ids,
                            attempt_id,
                            tool_call_id,
                            intent_digest,
                            effect_id,
                            completion,
                        ) {
                            Ok(()) => {}
                            Err(
                                error @ RuntimeDriverError::Port {
                                    boundary: "effect executor",
                                    ..
                                },
                            ) => {
                                executor_error.get_or_insert(error);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    if let Some(error) = executor_error {
                        return Err(error);
                    }
                    self.advance_after_effect_batch(
                        journal,
                        planner,
                        authorizer,
                        approval,
                        ids,
                        Ok(None),
                    )?
                }
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_provider_dispatch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
        completion: Result<Vec<ProviderEvent>, RuntimePortError>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.complete_provider_dispatch_with_input_sample(
            journal,
            planner,
            authorizer,
            approval,
            ids,
            attempt_id,
            completion,
            false,
            |_| None,
        )
    }

    /// Complete one model request and let the owner consider a retry or native continuation.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_provider_dispatch_with_retry(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
        completion: Result<Vec<ProviderEvent>, RuntimePortError>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.complete_provider_dispatch_with_input_sample(
            journal,
            planner,
            authorizer,
            approval,
            ids,
            attempt_id,
            completion,
            true,
            |_| None,
        )
    }

    /// Read the settled attempt after its batch commits and before any
    /// synchronous tool result or queued guidance compiles the next request.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_provider_dispatch_with_input_sample(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
        completion: Result<Vec<ProviderEvent>, RuntimePortError>,
        for_owner: bool,
        input_sample: impl FnOnce(&ModelAttemptState) -> Option<crate::ContextInputSample>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let matches_open_attempt = journal
            .projection()
            .current_attempt()
            .is_some_and(|attempt| {
                attempt.id() == &attempt_id
                    && (!attempt.transport_ended() || attempt.outcome().is_none())
            });
        if !matches_open_attempt {
            return Err(RuntimeDriverError::DispatchIdentityMismatch);
        }
        let events = match completion {
            Ok(events) => events,
            Err(source) if source.kind() == &RuntimePortErrorKind::ProviderDispatchNotStarted => {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::RecordProviderDispatchNotStartedAndFail {
                        attempt_id,
                        dispatch_not_started: crate::ProviderDispatchNotStarted::from_detail(
                            source.detail(),
                        ),
                    },
                    Vec::new(),
                )?;
                return Err(RuntimeDriverError::Port {
                    boundary: "Provider send",
                    source,
                });
            }
            Err(source)
                if source.kind() == &RuntimePortErrorKind::ProviderDispatchOutcomeUnknown =>
            {
                return self.fail_unconfirmed_provider_request(
                    journal,
                    ids,
                    "Provider request ended without a confirmed response",
                );
            }
            Err(source) => {
                return Err(RuntimeDriverError::Port {
                    boundary: "Provider send",
                    source,
                });
            }
        };
        self.process_provider_events(
            journal,
            planner,
            authorizer,
            approval,
            ids,
            &attempt_id,
            events,
            for_owner,
            input_sample,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn process_provider_events(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        expected_attempt_id: &ModelAttemptId,
        events: Vec<ProviderEvent>,
        for_owner: bool,
        input_sample: impl FnOnce(&ModelAttemptState) -> Option<crate::ContextInputSample>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let preflight = match self.preflight_provider_events(expected_attempt_id, &events) {
            Ok(preflight) => preflight,
            Err(RuntimeDriverError::InvalidProviderSequence(reason)) => {
                return self.fail_unconfirmed_provider_request(journal, ids, reason);
            }
            Err(error) => return Err(error),
        };
        let interrupting = journal
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.lifecycle() == crate::TurnLifecycle::Interrupting);
        let retry_advice = if for_owner
            && !interrupting
            && !events.iter().any(|event| {
                matches!(
                    event,
                    ProviderEvent::AssistantItemStarted { .. }
                        | ProviderEvent::ToolCallStarted { .. }
                )
            })
            && !preflight.diagnostics.iter().any(|diagnostic| {
                diagnostic.disposition() == crate::ProviderDiagnosticDisposition::RejectedUnsafe
            }) {
            match preflight.terminal.cause() {
                Some(crate::ProviderTerminalCause::Failure(error)) => error.retry_advice().copied(),
                _ => None,
            }
        } else {
            None
        };
        if let Some(rejection) = preflight.response_rejection {
            let turn_id = self.current_turn_id(journal)?;
            self.commit_action(
                journal,
                ids,
                ReducerAction::RecordRejectedProviderBatch {
                    attempt_id: expected_attempt_id.clone(),
                    usage: preflight.usage,
                    diagnostics: preflight.diagnostics,
                    terminal: preflight.terminal,
                    rejection,
                },
                vec![SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                    turn_id,
                    attempt_id: expected_attempt_id.clone(),
                    rejection,
                }],
            )?;
            return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                if interrupting {
                    TurnTerminalState::Interrupted
                } else {
                    TurnTerminalState::Failed
                },
            )));
        }
        let proposals = if interrupting {
            Vec::new()
        } else {
            preflight
                .accepted_calls
                .iter()
                .map(|call| {
                    ToolProposal::new(
                        call.tool_call_id.clone(),
                        call.name.clone(),
                        call.arguments.clone(),
                    )
                    .map_err(|_| {
                        RuntimeDriverError::InvalidProviderSequence(
                            "accepted Tool proposal is invalid",
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let turn_id = self.current_turn_id(journal)?;
        let observation = crate::provider_output::retain_observation(
            journal.projection().session_id(),
            &turn_id,
            expected_attempt_id,
            &preflight.terminal,
            preflight.observed_assistant_items,
            preflight.omitted_assistant_items,
        );
        let mut ledger_delta: Vec<_> = if interrupting {
            Vec::new()
        } else {
            preflight
                .accepted_assistant_items
                .iter()
                .map(|item| SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: turn_id.clone(),
                    attempt_id: expected_attempt_id.clone(),
                    assistant_item_id: item.assistant_item_id().clone(),
                    text: item.text().to_owned(),
                    continuation: item.continuation().cloned(),
                })
                .collect()
        };
        if let Some(observation) = &observation {
            ledger_delta.push(SemanticLedgerEntry::ProviderOutputObserved {
                turn_id: turn_id.clone(),
                attempt_id: expected_attempt_id.clone(),
                observation: observation.metadata(),
            });
        }
        let continuation_offered = preflight.continuation_offer.is_some();
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordProviderBatch {
                attempt_id: expected_attempt_id.clone(),
                continuation_offer: preflight.continuation_offer,
                observation,
                assistant_items: if interrupting {
                    Vec::new()
                } else {
                    preflight.accepted_assistant_items
                },
                proposals,
                usage: preflight.usage,
                diagnostics: preflight.diagnostics,
                terminal: preflight.terminal,
            },
            ledger_delta,
        )?;

        if interrupting {
            return self
                .settle_interrupt(journal, None, None, ids)
                .map(RuntimeProgress::Terminal)
                .map(RuntimeStep::Blocked);
        }

        if for_owner && continuation_offered {
            return Ok(RuntimeStep::Blocked(
                RuntimeProgress::ProviderContinuationPending {
                    checkpoint_attempt_id: expected_attempt_id.clone(),
                },
            ));
        }

        if let Some(advice) = retry_advice
            && journal.projection().current_turn().is_some_and(|turn| {
                turn.lifecycle() == crate::TurnLifecycle::Active
                    && turn.retry_failure(expected_attempt_id) == Some(advice)
                    && !turn
                        .attempts()
                        .iter()
                        .any(|attempt| attempt.retry_at_unix_ms().is_some())
            })
        {
            return Ok(RuntimeStep::Blocked(
                RuntimeProgress::ProviderRetryPending {
                    attempt_id: expected_attempt_id.clone(),
                    advice,
                },
            ));
        }

        self.context_compiler.set_input_sample(
            journal
                .projection()
                .current_attempt()
                .and_then(input_sample),
        );
        if let Some(step) =
            self.advance_tool_batch(journal, planner, authorizer, approval, ids, false)?
        {
            return Ok(step);
        }
        self.advance_turn_step(journal, planner, authorizer, approval, ids)
    }

    /// Validate a provider exchange without committing a turn or executing tools.
    pub fn accepted_provider_output(
        &self,
        attempt_id: &ModelAttemptId,
        events: &[ProviderEvent],
    ) -> Result<(Vec<CommittedAssistantItem>, Vec<FinalizedToolCall>), RuntimeDriverError> {
        let batch = self.preflight_provider_events(attempt_id, events)?;
        if let Some(rejection) = batch.response_rejection {
            return Err(RuntimeDriverError::ResponseRejected(rejection));
        }
        Ok((batch.accepted_assistant_items, batch.accepted_calls))
    }

    fn preflight_provider_events(
        &self,
        expected_attempt_id: &ModelAttemptId,
        events: &[ProviderEvent],
    ) -> Result<ProviderBatchPreflight, RuntimeDriverError> {
        // Compare deltas with the borrowed final value without buffering a second copy.
        // Only the ordered pass below can finalize a call or establish acceptance.
        let final_arguments: HashMap<_, _> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolCallFinalized {
                    tool_call_id,
                    arguments,
                    ..
                } => Some((tool_call_id, arguments.as_str())),
                _ => None,
            })
            .collect();
        let mut tool_calls: Vec<PendingToolCall> = Vec::new();
        let mut oversized_tool_arguments = None;
        let mut assistant_items: Vec<PendingAssistantItem> = Vec::new();
        let mut accepted_calls = Vec::new();
        let mut accepted_assistant_items = Vec::new();
        let mut response_rejection = None;
        let mut acceptance_seen = false;
        let mut continuation_offer = None;
        let mut transport_seen = false;
        let mut terminal = None;
        let mut usage = Vec::new();
        let mut diagnostics = Vec::new();
        let mut seen_diagnostics = HashSet::<&ProviderDiagnostic>::new();
        let mut rejected_unsafe_diagnostic = false;

        for event in events {
            self.ensure_attempt_identity(expected_attempt_id, event.attempt_id())?;
            if transport_seen || terminal.is_some() {
                let is_missing_boundary = matches!(event, ProviderEvent::TransportEnded { .. })
                    && !transport_seen
                    || matches!(event, ProviderEvent::Terminal { .. }) && terminal.is_none();
                if !is_missing_boundary {
                    return Err(RuntimeDriverError::InvalidProviderSequence(
                        "Provider lifecycle fact arrived after an end boundary",
                    ));
                }
            }
            if acceptance_seen
                && matches!(
                    event,
                    ProviderEvent::AssistantItemStarted { .. }
                        | ProviderEvent::AssistantTextDelta { .. }
                        | ProviderEvent::PublicReasoningDelta { .. }
                        | ProviderEvent::AssistantContinuation { .. }
                        | ProviderEvent::ToolCallStarted { .. }
                        | ProviderEvent::ToolArgumentsDelta { .. }
                        | ProviderEvent::ToolCallFinalized { .. }
                        | ProviderEvent::AssistantProposalAccepted { .. }
                        | ProviderEvent::AssistantItemFinalized { .. }
                        | ProviderEvent::AssistantCommentaryFinalized { .. }
                )
            {
                return Err(RuntimeDriverError::InvalidProviderSequence(
                    "item lifecycle changed after proposal acceptance",
                ));
            }

            match event {
                ProviderEvent::AssistantItemStarted {
                    assistant_item_id, ..
                } => {
                    if assistant_items
                        .iter()
                        .any(|pending| pending.assistant_item_id == *assistant_item_id)
                    {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "duplicate AssistantItemStarted",
                        ));
                    }
                    assistant_items.push(PendingAssistantItem {
                        assistant_item_id: assistant_item_id.clone(),
                        text: String::new(),
                        text_bytes: 0,
                        reasoning_bytes: 0,
                        continuation: None,
                        finalized: false,
                    });
                }
                ProviderEvent::AssistantTextDelta {
                    assistant_item_id,
                    fragment,
                    ..
                } => {
                    let pending = assistant_items
                        .iter_mut()
                        .find(|pending| pending.assistant_item_id == *assistant_item_id)
                        .ok_or(RuntimeDriverError::InvalidProviderSequence(
                            "assistant text precedes AssistantItemStarted",
                        ))?;
                    if pending.finalized || fragment.is_empty() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "assistant text is empty or follows item finalization",
                        ));
                    }
                    pending.text_bytes += fragment.len();
                    if pending.text_bytes <= crate::MAX_CONTEXT_FRAGMENT_BYTES {
                        pending.text.push_str(fragment);
                    } else {
                        pending.text.clear();
                    }
                }
                ProviderEvent::PublicReasoningDelta {
                    assistant_item_id,
                    fragment,
                    ..
                } => {
                    let pending = assistant_items
                        .iter_mut()
                        .find(|pending| pending.assistant_item_id == *assistant_item_id)
                        .ok_or(RuntimeDriverError::InvalidProviderSequence(
                            "reasoning delta precedes AssistantItemStarted",
                        ))?;
                    if pending.finalized || fragment.is_empty() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "reasoning delta is empty or follows item finalization",
                        ));
                    }
                    pending.reasoning_bytes =
                        pending.reasoning_bytes.saturating_add(fragment.len());
                    if pending.reasoning_bytes > MAX_TOOL_ARGUMENT_BYTES {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "reasoning text exceeds the bounded lifecycle buffer",
                        ));
                    }
                }
                ProviderEvent::AssistantContinuation {
                    assistant_item_id,
                    continuation,
                    ..
                } => {
                    let pending = assistant_items
                        .iter_mut()
                        .find(|pending| pending.assistant_item_id == *assistant_item_id)
                        .ok_or(RuntimeDriverError::InvalidProviderSequence(
                            "assistant continuation precedes AssistantItemStarted",
                        ))?;
                    if pending.finalized || pending.continuation.is_some() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "assistant continuation is duplicated or follows finalization",
                        ));
                    }
                    pending.continuation = Some(continuation.clone());
                }
                ProviderEvent::AssistantItemFinalized {
                    assistant_item_id, ..
                }
                | ProviderEvent::AssistantCommentaryFinalized {
                    assistant_item_id, ..
                } => {
                    let pending = assistant_items
                        .iter_mut()
                        .find(|pending| pending.assistant_item_id == *assistant_item_id)
                        .ok_or(RuntimeDriverError::InvalidProviderSequence(
                            "AssistantItemFinalized precedes AssistantItemStarted",
                        ))?;
                    if pending.finalized {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "assistant item was finalized more than once",
                        ));
                    }
                    pending.finalized = true;
                }
                ProviderEvent::ToolCallStarted {
                    tool_call_id, name, ..
                } => {
                    if name.trim().is_empty()
                        || tool_calls
                            .iter()
                            .any(|pending| pending.tool_call_id == *tool_call_id)
                    {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "duplicate or empty ToolCallStarted",
                        ));
                    }
                    tool_calls.push(PendingToolCall {
                        tool_call_id: tool_call_id.clone(),
                        name: name.clone(),
                        argument_bytes: 0,
                        finalized_arguments: None,
                    });
                }
                ProviderEvent::ToolArgumentsDelta {
                    tool_call_id,
                    fragment,
                    ..
                } => {
                    let pending = tool_calls
                        .iter_mut()
                        .find(|pending| pending.tool_call_id == *tool_call_id)
                        .ok_or(RuntimeDriverError::InvalidProviderSequence(
                            "Tool lifecycle fact precedes ToolCallStarted",
                        ))?;
                    if pending.finalized_arguments.is_some() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "Tool arguments changed after finalization",
                        ));
                    }
                    let end = pending.argument_bytes.saturating_add(fragment.len());
                    if let Some(arguments) = final_arguments.get(tool_call_id) {
                        if arguments.get(pending.argument_bytes..end) != Some(fragment.as_str()) {
                            return Err(RuntimeDriverError::InvalidProviderSequence(
                                "ToolCallFinalized does not match accumulated arguments",
                            ));
                        }
                    } else if end > MAX_TOOL_ARGUMENT_BYTES {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "Tool arguments exceed the bounded lifecycle buffer",
                        ));
                    }
                    pending.argument_bytes = end;
                }
                ProviderEvent::ToolCallFinalized {
                    tool_call_id,
                    arguments,
                    ..
                } => {
                    let pending = tool_calls
                        .iter_mut()
                        .find(|pending| pending.tool_call_id == *tool_call_id)
                        .ok_or(RuntimeDriverError::InvalidProviderSequence(
                            "Tool lifecycle fact precedes ToolCallStarted",
                        ))?;
                    let parsed_arguments: serde_json::Value = serde_json::from_str(arguments)
                        .map_err(|_| {
                            RuntimeDriverError::InvalidProviderSequence(
                                "ToolCallFinalized arguments are not valid JSON",
                            )
                        })?;
                    if !parsed_arguments.is_object() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "final Tool arguments must be a bounded JSON object",
                        ));
                    }
                    if pending.finalized_arguments.is_some()
                        || (pending.argument_bytes != 0
                            && pending.argument_bytes != arguments.len())
                    {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "ToolCallFinalized does not match accumulated arguments",
                        ));
                    }
                    if arguments.len() > MAX_TOOL_ARGUMENT_BYTES {
                        oversized_tool_arguments.get_or_insert(arguments.len());
                    }
                    pending.finalized_arguments = Some(arguments);
                }
                ProviderEvent::AssistantProposalAccepted {
                    assistant_item_ids,
                    tool_call_ids,
                    ..
                } => {
                    if acceptance_seen || assistant_item_ids.is_empty() && tool_call_ids.is_empty()
                    {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "proposal acceptance is duplicate or empty",
                        ));
                    }
                    if assistant_item_ids.iter().collect::<HashSet<_>>().len()
                        != assistant_item_ids.len()
                        || tool_call_ids.iter().collect::<HashSet<_>>().len() != tool_call_ids.len()
                    {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "proposal acceptance contains duplicate item identities",
                        ));
                    }
                    let finalized_assistant_ids = assistant_items
                        .iter()
                        .filter(|pending| pending.finalized)
                        .map(|pending| pending.assistant_item_id.clone())
                        .collect::<Vec<_>>();
                    let finalized_tool_ids = tool_calls
                        .iter()
                        .filter(|pending| pending.finalized_arguments.is_some())
                        .map(|pending| pending.tool_call_id.clone())
                        .collect::<Vec<_>>();
                    if assistant_items.iter().any(|pending| !pending.finalized)
                        || tool_calls
                            .iter()
                            .any(|pending| pending.finalized_arguments.is_none())
                        || finalized_assistant_ids != *assistant_item_ids
                        || finalized_tool_ids != *tool_call_ids
                    {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "proposal acceptance does not exactly cover finalized items",
                        ));
                    }
                    if let Some(pending) = assistant_items
                        .iter()
                        .find(|pending| pending.text_bytes > crate::MAX_CONTEXT_FRAGMENT_BYTES)
                    {
                        response_rejection =
                            Some(ResponseRejection::AssistantTextCapacityExceeded {
                                actual_bytes: pending.text_bytes,
                                limit_bytes: crate::MAX_CONTEXT_FRAGMENT_BYTES,
                            });
                    } else {
                        accepted_assistant_items = assistant_item_ids
                            .iter()
                            .map(|assistant_item_id| {
                                let pending = assistant_items
                                    .iter()
                                    .find(|pending| pending.assistant_item_id == *assistant_item_id)
                                    .expect("accepted assistant items were checked as finalized");
                                CommittedAssistantItem::new(
                                    assistant_item_id.clone(),
                                    pending.text.clone(),
                                )
                                .map(|item| item.with_continuation(pending.continuation.clone()))
                                .map_err(RuntimeDriverError::Context)
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        let assistant_replay_bytes = accepted_assistant_items
                            .iter()
                            .try_fold(0usize, |total, item| {
                                total.checked_add(item.text().len()).and_then(|total| {
                                    total.checked_add(
                                        item.continuation()
                                            .map_or(0, |continuation| continuation.as_str().len()),
                                    )
                                })
                            })
                            .ok_or(RuntimeDriverError::InvalidProviderSequence(
                                "assistant response replay footprint overflows",
                            ))?;
                        if assistant_replay_bytes > MAX_RESPONSE_REPLAY_BYTES {
                            response_rejection = Some(ResponseRejection::ReplayCapacityExceeded {
                                actual_bytes: assistant_replay_bytes,
                                limit_bytes: MAX_RESPONSE_REPLAY_BYTES,
                            });
                        }
                    }
                    for pending in &tool_calls {
                        let arguments = pending
                            .finalized_arguments
                            .expect("accepted Tool calls were checked as finalized");
                        if arguments.len() > MAX_TOOL_ARGUMENT_BYTES {
                            if pending.name.len() > crate::MAX_TOOL_NAME_BYTES {
                                return Err(RuntimeDriverError::InvalidProviderSequence(
                                    "accepted Tool proposal is invalid",
                                ));
                            }
                            continue;
                        }
                        accepted_calls.push(FinalizedToolCall {
                            attempt_id: expected_attempt_id.clone(),
                            tool_call_id: pending.tool_call_id.clone(),
                            name: pending.name.clone(),
                            arguments: arguments.to_owned(),
                        });
                    }
                    acceptance_seen = true;
                }
                ProviderEvent::UsageObserved {
                    usage: observed, ..
                } => usage.push(observed.clone()),
                ProviderEvent::DiagnosticObserved { diagnostic, .. } => {
                    rejected_unsafe_diagnostic |= diagnostic.disposition()
                        == crate::ProviderDiagnosticDisposition::RejectedUnsafe;
                    if seen_diagnostics.insert(diagnostic) {
                        diagnostics.push(diagnostic.clone());
                    }
                }
                ProviderEvent::ContinuationOffered { offer, .. } => {
                    if continuation_offer.replace(offer.clone()).is_some() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "Provider offered more than one continuation for a hop",
                        ));
                    }
                }
                ProviderEvent::TransportEnded { .. } => {
                    if transport_seen {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "Provider transport ended more than once",
                        ));
                    }
                    transport_seen = true;
                }
                ProviderEvent::Terminal {
                    terminal: observed, ..
                } => {
                    if terminal.is_some() {
                        return Err(RuntimeDriverError::InvalidProviderSequence(
                            "Provider terminal outcome was recorded more than once",
                        ));
                    }
                    terminal = Some(observed.clone());
                }
            }
        }

        let terminal = terminal.ok_or(RuntimeDriverError::InvalidProviderSequence(
            "Provider batch has no terminal outcome",
        ))?;
        if matches!(
            terminal.cause(),
            Some(crate::ProviderTerminalCause::NotDispatched)
        ) {
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "Provider batch cannot assert an owner-local undispatched request",
            ));
        }
        if !transport_seen {
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "Provider batch has no transport end fact",
            ));
        }
        if terminal.outcome() == crate::ModelAttemptOutcome::Completed {
            if !acceptance_seen || rejected_unsafe_diagnostic {
                return Err(RuntimeDriverError::InvalidProviderSequence(
                    "Completed Provider batch lacks a safe accepted proposal",
                ));
            }
        } else if acceptance_seen {
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "non-success terminal outcome cannot carry an accepted proposal",
            ));
        } else if oversized_tool_arguments.is_some() {
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "Tool arguments exceed the bounded lifecycle buffer",
            ));
        }
        if continuation_offer.is_some()
            && (terminal.outcome() != crate::ModelAttemptOutcome::Incomplete
                || rejected_unsafe_diagnostic)
        {
            return Err(RuntimeDriverError::InvalidProviderSequence(
                "Provider continuation offer lacks a safe incomplete terminal",
            ));
        }
        if let Some(actual_bytes) = oversized_tool_arguments {
            response_rejection.get_or_insert(ResponseRejection::ToolArgumentsCapacityExceeded {
                actual_bytes,
                limit_bytes: MAX_TOOL_ARGUMENT_BYTES,
            });
        }
        if response_rejection.is_some() {
            for call in &accepted_calls {
                ToolProposal::new(
                    call.tool_call_id.clone(),
                    call.name.clone(),
                    call.arguments.clone(),
                )
                .map_err(|_| {
                    RuntimeDriverError::InvalidProviderSequence("accepted Tool proposal is invalid")
                })?;
            }
            accepted_calls.clear();
            accepted_assistant_items.clear();
        }

        let (observed_assistant_items, omitted_assistant_items) = if terminal.outcome()
            != crate::ModelAttemptOutcome::Completed
            && !rejected_unsafe_diagnostic
        {
            let mut observed = Vec::new();
            let mut omitted = (0, 0);
            for item in assistant_items {
                if item.text_bytes > crate::MAX_CONTEXT_FRAGMENT_BYTES {
                    omitted.0 += 1;
                    omitted.1 += item.text_bytes;
                } else if !item.text.is_empty() {
                    observed.push((item.assistant_item_id, item.text));
                }
            }
            (observed, omitted)
        } else {
            (Vec::new(), (0, 0))
        };
        Ok(ProviderBatchPreflight {
            accepted_calls,
            accepted_assistant_items,
            observed_assistant_items,
            omitted_assistant_items,
            response_rejection,
            continuation_offer,
            usage,
            diagnostics,
            terminal,
        })
    }

    fn pending_intent_call(
        &self,
        journal: &dyn RuntimeJournal,
        attempt_id: &ModelAttemptId,
    ) -> Result<Option<FinalizedToolCall>, RuntimeDriverError> {
        let attempt = journal
            .projection()
            .current_turn()
            .and_then(|turn| turn.attempts().last())
            .filter(|attempt| attempt.id() == attempt_id)
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        Ok(attempt
            .tool_calls()
            .iter()
            .find(|tool_call| {
                tool_call.intent().is_none() && tool_call.committed_outcome().is_none()
            })
            .map(|tool_call| FinalizedToolCall {
                attempt_id: attempt.id().clone(),
                tool_call_id: tool_call.tool_call_id().clone(),
                name: tool_call.proposal().name().to_owned(),
                arguments: tool_call.proposal().finalized_arguments().to_owned(),
            }))
    }

    fn commit_tool_intent(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: &ModelAttemptId,
        call: &FinalizedToolCall,
        intent: &ToolIntent,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let turn_id = self.current_turn_id(journal)?;
        let proposal = call.proposal()?;
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordToolIntent {
                attempt_id: attempt_id.clone(),
                intent: intent.clone(),
            },
            vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id: attempt_id.clone(),
                tool_call_id: call.tool_call_id.clone(),
                proposal,
                intent: intent.clone(),
            }],
        )
    }

    fn advance_tool_batch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        recovering: bool,
    ) -> Result<Option<RuntimeStep>, RuntimeDriverError> {
        loop {
            if !recovering
                && let Some(step) = self.try_dispatch_independent_read_pair(
                    journal, planner, authorizer, approval, ids,
                )?
            {
                return Ok(Some(step));
            }
            if let Some(step) =
                self.advance_tool_calls(journal, authorizer, approval, ids, recovering)?
            {
                return Ok(Some(step));
            }
            let attempt = journal
                .projection()
                .current_attempt()
                .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
            if attempt
                .tool_calls()
                .iter()
                .any(crate::ToolCallState::has_unknown_effect_outcome)
            {
                return Ok(None);
            }
            if !attempt.transport_ended()
                || attempt.outcome() != Some(crate::ModelAttemptOutcome::Completed)
            {
                return Ok(None);
            }
            let attempt_id = attempt.id().clone();
            let Some(call) = self.pending_intent_call(journal, &attempt_id)? else {
                return Ok(None);
            };
            self.plan_intentless_tool_call(journal, planner, ids, call)?;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_dispatch_independent_read_pair(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
    ) -> Result<Option<RuntimeStep>, RuntimeDriverError> {
        let (attempt_id, first_call, second_call) = {
            let attempt = journal
                .projection()
                .current_attempt()
                .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
            if !attempt.transport_ended()
                || attempt.outcome() != Some(crate::ModelAttemptOutcome::Completed)
            {
                return Ok(None);
            }
            let Some(first_index) = attempt
                .tool_calls()
                .iter()
                .position(|call| call.committed_outcome().is_none())
            else {
                return Ok(None);
            };
            let second_index = first_index + 1;
            if second_index >= attempt.tool_calls().len() {
                return Ok(None);
            }
            let first = &attempt.tool_calls()[first_index];
            let second = &attempt.tool_calls()[second_index];
            if second.committed_outcome().is_some()
                || !first.effects().is_empty()
                || !second.effects().is_empty()
            {
                return Ok(None);
            }
            let finalized = |tool_call: &crate::ToolCallState| FinalizedToolCall {
                attempt_id: attempt.id().clone(),
                tool_call_id: tool_call.tool_call_id().clone(),
                name: tool_call.proposal().name().to_owned(),
                arguments: tool_call.proposal().finalized_arguments().to_owned(),
            };
            (attempt.id().clone(), finalized(first), finalized(second))
        };

        let Some(first_intent) =
            self.plan_and_record_tool_call(journal, planner, ids, &first_call, true)?
        else {
            return Ok(None);
        };
        if !is_batchable_independent_read(planner, &first_intent) {
            return Ok(None);
        }

        // A later rejected proposal is deliberately left uncommitted here so
        // its visible result follows the earlier call's completion.
        let Some(second_intent) =
            self.plan_and_record_tool_call(journal, planner, ids, &second_call, false)?
        else {
            return Ok(None);
        };
        if !is_batchable_independent_read(planner, &second_intent) {
            return Ok(None);
        }

        let turn_id = self.current_turn_id(journal)?;
        match self.authorize_durable_tool(
            journal,
            authorizer,
            approval,
            ids,
            &first_call,
            &first_intent,
        )? {
            DurableToolAuthorization::Approved => {}
            DurableToolAuthorization::Denied => {
                self.commit_tool_outcome(journal, ids, &attempt_id, &first_intent, turn_id)?;
                return Ok(None);
            }
            DurableToolAuthorization::Blocked(step) => return Ok(Some(step)),
        }

        match self.authorize_durable_tool(
            journal,
            authorizer,
            approval,
            ids,
            &second_call,
            &second_intent,
        )? {
            DurableToolAuthorization::Approved => {}
            DurableToolAuthorization::Denied => {
                return self.advance_authorized_tool(
                    journal,
                    ids,
                    first_call,
                    first_intent,
                    turn_id,
                );
            }
            DurableToolAuthorization::Blocked(step) => return Ok(Some(step)),
        }

        let first_dispatch = self.start_independent_read_dispatch(
            journal,
            ids,
            first_call,
            first_intent,
            turn_id.clone(),
        )?;
        let second_dispatch = self.start_independent_read_dispatch(
            journal,
            ids,
            second_call,
            second_intent,
            turn_id,
        )?;
        Ok(Some(RuntimeStep::ParallelEffectDispatch(vec![
            first_dispatch,
            second_dispatch,
        ])))
    }

    fn start_independent_read_dispatch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        call: FinalizedToolCall,
        intent: ToolIntent,
        turn_id: TurnId,
    ) -> Result<EffectDispatch, RuntimeDriverError> {
        match self.advance_authorized_tool(journal, ids, call, intent, turn_id)? {
            Some(RuntimeStep::EffectDispatch(dispatch)) => Ok(*dispatch),
            _ => Err(RuntimeDriverError::RecoveryCannotAdvance),
        }
    }

    fn plan_intentless_tool_call(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        ids: &mut dyn RuntimeIds,
        call: FinalizedToolCall,
    ) -> Result<(), RuntimeDriverError> {
        self.plan_and_record_tool_call(journal, planner, ids, &call, true)?;
        Ok(())
    }

    fn plan_and_record_tool_call(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        ids: &mut dyn RuntimeIds,
        call: &FinalizedToolCall,
        commit_rejection: bool,
    ) -> Result<Option<ToolIntent>, RuntimeDriverError> {
        if let Some(intent) = journal
            .projection()
            .current_turn()
            .and_then(|turn| {
                turn.attempts()
                    .iter()
                    .find(|attempt| attempt.id() == call.attempt_id())
            })
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|tool_call| tool_call.tool_call_id() == call.tool_call_id())
            })
            .and_then(crate::ToolCallState::intent)
        {
            return Ok(Some(intent.clone()));
        }

        match self.plan_tool(planner, call)? {
            ToolPlan::Accepted(intent) => {
                if intent.tool_call_id() != call.tool_call_id() {
                    return Err(RuntimeDriverError::PlannerIdentityMismatch);
                }
                if !intent.has_canonical_digest_v1() {
                    return Err(RuntimeDriverError::PlannerNonCanonicalIntent);
                }
                self.commit_tool_intent(journal, ids, call.attempt_id(), call, &intent)?;
                Ok(Some(intent))
            }
            ToolPlan::Rejected { message } => {
                if commit_rejection {
                    self.commit_tool_proposal_rejection(
                        journal,
                        ids,
                        call.attempt_id(),
                        call.tool_call_id(),
                        message,
                    )?;
                }
                Ok(None)
            }
        }
    }

    fn plan_tool(
        &self,
        planner: &mut dyn ToolPlanner,
        call: &FinalizedToolCall,
    ) -> Result<ToolPlan, RuntimeDriverError> {
        match planner.plan(call) {
            Ok(intent) => Ok(ToolPlan::Accepted(intent)),
            Err(source) if source.kind() == &RuntimePortErrorKind::ToolPlanningRejected => {
                Ok(ToolPlan::Rejected {
                    message: source.detail().to_owned(),
                })
            }
            Err(source) => Err(RuntimeDriverError::Port {
                boundary: "Tool planner",
                source,
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_durable_tool(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        call: FinalizedToolCall,
        intent: ToolIntent,
    ) -> Result<Option<RuntimeStep>, RuntimeDriverError> {
        let turn_id = self.current_turn_id(journal)?;
        match self.authorize_durable_tool(journal, authorizer, approval, ids, &call, &intent)? {
            DurableToolAuthorization::Approved => {
                self.advance_authorized_tool(journal, ids, call, intent, turn_id)
            }
            DurableToolAuthorization::Denied => {
                self.commit_tool_outcome(journal, ids, &call.attempt_id, &intent, turn_id)?;
                Ok(None)
            }
            DurableToolAuthorization::Blocked(step) => Ok(Some(step)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn authorize_durable_tool(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        call: &FinalizedToolCall,
        intent: &ToolIntent,
    ) -> Result<DurableToolAuthorization, RuntimeDriverError> {
        let turn_id = self.current_turn_id(journal)?;
        let (recorded_authorization, recorded_approval) =
            self.tool_decisions(journal, call.attempt_id(), call.tool_call_id())?;
        let authorization = match recorded_authorization {
            Some(authorization) => authorization,
            None => {
                let authorization =
                    authorizer
                        .authorize(intent)
                        .map_err(|source| RuntimeDriverError::Port {
                            boundary: "authorization",
                            source,
                        })?;
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::ResolveToolAuthorization {
                        attempt_id: call.attempt_id.clone(),
                        tool_call_id: call.tool_call_id.clone(),
                        intent_digest: intent.digest().clone(),
                        decision: authorization,
                    },
                    Vec::new(),
                )?;
                authorization
            }
        };
        if authorization == AuthorizationDecision::Denied {
            return Ok(DurableToolAuthorization::Denied);
        }

        if is_approval_free_builtin_intent(intent) {
            return Ok(DurableToolAuthorization::Approved);
        }

        let (approval_id, recorded_decision) = match recorded_approval {
            Some(state) => (state.approval_id().clone(), state.decision()),
            None => {
                let approval_id = self.next_approval_id(ids)?;
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::request_approval(
                        call.attempt_id(),
                        call.tool_call_id(),
                        intent.digest(),
                        &approval_id,
                        approval.request_rules(call.attempt_id()),
                    ),
                    Vec::new(),
                )?;
                (approval_id, None)
            }
        };
        let approval_decision = match recorded_decision {
            Some(decision) => decision,
            None => {
                let Some(resolution) = approval.decide(&approval_id, intent).map_err(|source| {
                    RuntimeDriverError::Port {
                        boundary: "approval",
                        source,
                    }
                })?
                else {
                    return Ok(DurableToolAuthorization::Blocked(RuntimeStep::Blocked(
                        RuntimeProgress::ApprovalPending {
                            attempt_id: call.attempt_id.clone(),
                            tool_call_id: call.tool_call_id.clone(),
                            approval_id,
                            intent_digest: intent.digest().clone(),
                        },
                    )));
                };
                let decision = resolution.decision;
                let rejection_note = resolution.rejection_note;
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::ResolveToolApproval {
                        attempt_id: call.attempt_id.clone(),
                        tool_call_id: call.tool_call_id.clone(),
                        intent_digest: intent.digest().clone(),
                        approval_id: approval_id.clone(),
                        decision,
                        rejection_note: rejection_note.clone(),
                    },
                    vec![SemanticLedgerEntry::ApprovalResolved {
                        turn_id: turn_id.clone(),
                        attempt_id: call.attempt_id.clone(),
                        tool_call_id: call.tool_call_id.clone(),
                        intent_digest: intent.digest().clone(),
                        approval_id: approval_id.clone(),
                        decision,
                        rejection_note,
                    }],
                )?;
                decision
            }
        };
        if approval_decision == ApprovalDecision::Deny {
            return Ok(DurableToolAuthorization::Denied);
        }

        Ok(DurableToolAuthorization::Approved)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_effect_dispatch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
        completion: Result<ToolHandlerReturn, RuntimePortError>,
        next_context_compiler: Result<Option<ContextCompiler>, RuntimePortError>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        self.record_effect_dispatch_result(
            journal,
            ids,
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
            completion,
        )?;
        self.advance_after_effect_batch(
            journal,
            planner,
            authorizer,
            approval,
            ids,
            next_context_compiler,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_effect_dispatch_result(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
        completion: Result<ToolHandlerReturn, RuntimePortError>,
    ) -> Result<(), RuntimeDriverError> {
        let recovery = journal
            .projection()
            .current_turn()
            .and_then(|turn| {
                turn.attempts()
                    .iter()
                    .find(|attempt| attempt.id() == &attempt_id)
            })
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|tool_call| tool_call.tool_call_id() == &tool_call_id)
            })
            .and_then(|tool_call| {
                let intent = tool_call.intent()?;
                if intent.digest() != &intent_digest {
                    return None;
                }
                let effect = tool_call.effects().last()?;
                if effect.effect_id() != &effect_id || effect.phase() != ToolEffectPhase::Started {
                    return None;
                }
                Some(effect.recovery().clone())
            })
            .ok_or(RuntimeDriverError::DispatchIdentityMismatch)?;
        let handler_return = completion.map_err(|source| RuntimeDriverError::Port {
            boundary: "effect executor",
            source,
        })?;
        if handler_return.effect_id() != &effect_id {
            return Err(RuntimeDriverError::HandlerEffectMismatch);
        }
        let outcome = if matches!(
            recovery,
            EffectRecovery::ReconcileBeforeRetry | EffectRecovery::ManualRecovery
        ) && handler_return.outcome() == EffectOutcome::TimedOut
        {
            EffectOutcome::OutcomeUnknown
        } else {
            handler_return.outcome()
        };
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordToolEffectOutcome {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest,
                effect_id,
                outcome,
                result: Some(handler_return.result().clone()),
            },
            Vec::new(),
        )?;
        Ok(())
    }

    pub fn advance_after_effect_batch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        next_context_compiler: Result<Option<ContextCompiler>, RuntimePortError>,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        match next_context_compiler {
            Ok(Some(context_compiler)) => self.context_compiler = context_compiler,
            Ok(None) => {}
            Err(source) => {
                let turn_id = self.current_turn_id(journal)?;
                let (attempt_id, pending_outcomes) = {
                    let attempt = journal
                        .projection()
                        .current_attempt()
                        .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
                    let outcomes = attempt
                        .tool_calls()
                        .iter()
                        .filter_map(|tool_call| {
                            if tool_call.committed_outcome().is_some() {
                                return None;
                            }
                            let intent = tool_call.intent()?.clone();
                            (tool_call.effects().len() == intent.effects().len()
                                && tool_call.effects().last().is_some_and(|effect| {
                                    matches!(effect.phase(), ToolEffectPhase::OutcomeRecorded(_))
                                }))
                            .then_some(intent)
                        })
                        .collect::<Vec<_>>();
                    (attempt.id().clone(), outcomes)
                };
                for intent in pending_outcomes {
                    self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                }
                let has_unknown_effect = journal
                    .projection()
                    .current_attempt()
                    .expect("the settled batch retains its current attempt")
                    .tool_calls()
                    .iter()
                    .any(crate::ToolCallState::has_unknown_effect_outcome);
                self.commit_action(
                    journal,
                    ids,
                    if has_unknown_effect {
                        ReducerAction::RequireRecovery
                    } else {
                        ReducerAction::FailTurn { reason: None }
                    },
                    Vec::new(),
                )?;
                return Err(RuntimeDriverError::Port {
                    boundary: "Workspace instructions",
                    source,
                });
            }
        }

        if journal
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.lifecycle() == crate::TurnLifecycle::Interrupting)
        {
            return self
                .settle_interrupt(journal, None, None, ids)
                .map(RuntimeProgress::Terminal)
                .map(RuntimeStep::Blocked);
        }
        if let Some(step) =
            self.advance_tool_batch(journal, planner, authorizer, approval, ids, false)?
        {
            return Ok(step);
        }
        self.advance_turn_step(journal, planner, authorizer, approval, ids)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn respond_to_user_interaction_until_blocked(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        provider: &mut dyn ProviderPort,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        executor: &mut dyn EffectExecutor,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        result: ToolResult,
    ) -> Result<RuntimeProgress, RuntimeDriverError> {
        let step = self.respond_to_user_interaction_step(
            journal,
            planner,
            authorizer,
            approval,
            ids,
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest,
            result,
        )?;
        self.drive_step_sync(
            journal, provider, planner, authorizer, approval, executor, ids, step,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn respond_to_user_interaction_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        result: ToolResult,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let effect_to_record = journal
            .projection()
            .current_turn()
            .filter(|turn| turn.id() == &turn_id)
            .and_then(|turn| {
                turn.attempts()
                    .iter()
                    .find(|attempt| attempt.id() == &attempt_id)
            })
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|tool_call| tool_call.tool_call_id() == &tool_call_id)
            })
            .filter(|tool_call| {
                tool_call.committed_outcome().is_none()
                    && tool_call.intent().is_some_and(|intent| {
                        intent.digest() == &intent_digest
                            && is_builtin_user_interaction_intent(intent)
                    })
            })
            .and_then(|tool_call| tool_call.effect())
            .and_then(|effect| match effect.phase() {
                ToolEffectPhase::Prepared => Some(Some(effect.effect_id().clone())),
                ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
                    if effect.result() == Some(&result) =>
                {
                    Some(None)
                }
                _ => None,
            })
            .ok_or(RuntimeDriverError::UserInteractionIdentityMismatch)?;

        if let Some(effect_id) = effect_to_record {
            self.commit_action(
                journal,
                ids,
                ReducerAction::RecordUserInteractionResponse {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    intent_digest,
                    effect_id,
                    result,
                },
                Vec::new(),
            )?;
        }

        if let Some(step) =
            self.advance_tool_batch(journal, planner, authorizer, approval, ids, false)?
        {
            return Ok(step);
        }
        self.advance_turn_step(journal, planner, authorizer, approval, ids)
    }

    fn advance_authorized_tool(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        call: FinalizedToolCall,
        intent: ToolIntent,
        turn_id: TurnId,
    ) -> Result<Option<RuntimeStep>, RuntimeDriverError> {
        let effects = journal
            .projection()
            .current_turn()
            .and_then(|turn| {
                turn.attempts()
                    .iter()
                    .find(|attempt| attempt.id() == &call.attempt_id)
            })
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|tool_call| tool_call.tool_call_id() == &call.tool_call_id)
            })
            .map(|tool_call| tool_call.effects().to_vec())
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;

        let (effect, prepared) = match effects.last() {
            None => (
                intent
                    .effects()
                    .first()
                    .cloned()
                    .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?,
                false,
            ),
            Some(effect) if effect.phase() == ToolEffectPhase::Prepared => {
                let planned = intent
                    .effects()
                    .get(effects.len() - 1)
                    .filter(|planned| planned.effect_id() == effect.effect_id())
                    .cloned()
                    .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
                (planned, true)
            }
            Some(effect)
                if matches!(effect.phase(), ToolEffectPhase::OutcomeRecorded(outcome)
                    if outcome != EffectOutcome::Applied
                        || effects.len() == intent.effects().len()) =>
            {
                self.commit_tool_outcome(journal, ids, &call.attempt_id, &intent, turn_id)?;
                return Ok(None);
            }
            Some(effect)
                if effect.phase() == ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied) =>
            {
                let planned = intent
                    .effects()
                    .get(effects.len())
                    .cloned()
                    .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
                (planned, false)
            }
            Some(_) => return Err(RuntimeDriverError::RecoveryCannotAdvance),
        };

        if !prepared {
            self.commit_action(
                journal,
                ids,
                ReducerAction::PrepareToolEffect {
                    attempt_id: call.attempt_id.clone(),
                    tool_call_id: call.tool_call_id.clone(),
                    intent_digest: intent.digest().clone(),
                    effect_id: effect.effect_id().clone(),
                },
                Vec::new(),
            )?;
        }
        if is_builtin_user_interaction_intent(&intent) {
            return Ok(Some(RuntimeStep::Blocked(
                RuntimeProgress::UserInteractionPending {
                    attempt_id: call.attempt_id,
                    tool_call_id: call.tool_call_id,
                    intent_digest: intent.digest().clone(),
                },
            )));
        }
        if intent.normalized_operation() == MANAGED_MUTATION_OPERATION_NAME_V1 {
            return Ok(Some(RuntimeStep::Blocked(
                RuntimeProgress::ManagedEffectPrepared {
                    attempt_id: call.attempt_id,
                    tool_call_id: call.tool_call_id,
                },
            )));
        }
        let started = self.commit_action(
            journal,
            ids,
            ReducerAction::StartToolEffect {
                attempt_id: call.attempt_id.clone(),
                tool_call_id: call.tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                effect_id: effect.effect_id().clone(),
            },
            Vec::new(),
        )?;
        if started != JournalCommit::Committed {
            return Err(RuntimeDriverError::DispatchReceiptLost);
        }
        let dispatch = EffectDispatch::new(EffectExecutionRequest::new(
            call.attempt_id.clone(),
            intent.clone(),
            effect.clone(),
        ));
        Ok(Some(RuntimeStep::EffectDispatch(Box::new(dispatch))))
    }

    fn advance_tool_calls(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
        recovering: bool,
    ) -> Result<Option<RuntimeStep>, RuntimeDriverError> {
        let turn_id = self.current_turn_id(journal)?;
        let candidates: Vec<(
            ModelAttemptId,
            FinalizedToolCall,
            ToolIntent,
            Vec<crate::ToolEffectState>,
            bool,
        )> = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?
            .attempts()
            .iter()
            .flat_map(|attempt| {
                attempt.tool_calls().iter().filter_map(|tool_call| {
                    if tool_call.committed_outcome().is_some() {
                        return None;
                    }
                    Some((
                        attempt.id().clone(),
                        FinalizedToolCall {
                            attempt_id: attempt.id().clone(),
                            tool_call_id: tool_call.tool_call_id().clone(),
                            name: tool_call.proposal().name().to_owned(),
                            arguments: tool_call.proposal().finalized_arguments().to_owned(),
                        },
                        tool_call.intent()?.clone(),
                        tool_call.effects().to_vec(),
                        tool_call.authorization() == Some(AuthorizationDecision::Denied)
                            || tool_call
                                .approval()
                                .and_then(|approval| approval.decision())
                                == Some(ApprovalDecision::Deny),
                    ))
                })
            })
            .collect();

        for (attempt_id, call, intent, effects, denied) in candidates {
            if denied {
                self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                continue;
            }
            if effects.is_empty() {
                if let Some(step) =
                    self.execute_durable_tool(journal, authorizer, approval, ids, call, intent)?
                {
                    return Ok(Some(step));
                }
                continue;
            }
            match effects.last() {
                Some(effect) if effect.phase() == ToolEffectPhase::Started && recovering => {
                    let planned = intent
                        .effects()
                        .iter()
                        .find(|planned| planned.effect_id() == effect.effect_id())
                        .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
                    self.commit_action(
                        journal,
                        ids,
                        ReducerAction::RecordToolEffectOutcome {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: intent.tool_call_id().clone(),
                            intent_digest: intent.digest().clone(),
                            effect_id: planned.effect_id().clone(),
                            outcome: EffectOutcome::OutcomeUnknown,
                            result: None,
                        },
                        Vec::new(),
                    )?;
                    self.commit_tool_outcome(journal, ids, &attempt_id, &intent, turn_id.clone())?;
                }
                Some(_) => {
                    if let Some(step) =
                        self.advance_authorized_tool(journal, ids, call, intent, turn_id.clone())?
                    {
                        return Ok(Some(step));
                    }
                }
                None => unreachable!("empty effects were handled above"),
            }
        }
        Ok(None)
    }

    fn tool_decisions(
        &self,
        journal: &dyn RuntimeJournal,
        attempt_id: &ModelAttemptId,
        tool_call_id: &ToolCallId,
    ) -> Result<(Option<AuthorizationDecision>, Option<crate::ApprovalState>), RuntimeDriverError>
    {
        let tool_call = journal
            .projection()
            .current_turn()
            .and_then(|turn| {
                turn.attempts()
                    .iter()
                    .find(|attempt| attempt.id() == attempt_id)
            })
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|tool_call| tool_call.tool_call_id() == tool_call_id)
            })
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        Ok((tool_call.authorization(), tool_call.approval().cloned()))
    }

    fn schedule_after_tool_batch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        ids: &mut dyn RuntimeIds,
    ) -> Result<(), RuntimeDriverError> {
        let (attempt_id, planned) = {
            let projection = journal.projection();
            let turn = projection
                .current_turn()
                .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
            let attempt = turn
                .attempts()
                .last()
                .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
            if attempt.outcome() != Some(crate::ModelAttemptOutcome::Completed)
                || !attempt.transport_ended()
                || attempt.tool_calls().is_empty()
                || attempt
                    .tool_calls()
                    .iter()
                    .any(|tool_call| tool_call.committed_outcome().is_none())
                || attempt
                    .tool_calls()
                    .iter()
                    .any(crate::ToolCallState::has_unknown_effect_outcome)
                || attempt.tool_calls().iter().any(|tool_call| {
                    tool_call
                        .intent()
                        .is_some_and(|intent| intent.principal().kind() == ToolPrincipalKind::Hook)
                })
            {
                return Ok(());
            }
            let attempt_id = attempt.id().clone();
            let planned = planner.after_tool_batch(projection.session_id(), turn.id(), attempt);
            (attempt_id, planned)
        };

        let intents = match planned {
            Ok(intents) => intents,
            Err(source) => {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::FailTurn { reason: None },
                    Vec::new(),
                )?;
                return Err(RuntimeDriverError::Port {
                    boundary: "after-tool-batch Hook planner",
                    source,
                });
            }
        };
        if intents.is_empty() {
            return Ok(());
        }
        match self.commit_hook_intent_batch(journal, ids, &attempt_id, intents) {
            Ok(_) => Ok(()),
            Err(error @ RuntimeDriverError::Reducer(_)) => {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::FailTurn { reason: None },
                    Vec::new(),
                )?;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn commit_hook_intent_batch(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: &ModelAttemptId,
        intents: Vec<ToolIntent>,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let turn_id = self.current_turn_id(journal)?;
        let ledger_delta = intents
            .iter()
            .map(|intent| {
                let proposal = ToolProposal::new(
                    intent.tool_call_id().clone(),
                    intent.normalized_operation().to_owned(),
                    intent.normalized_arguments().to_owned(),
                )
                .map_err(|_| {
                    RuntimeDriverError::InvalidProviderSequence(
                        "Hook intent cannot form its internal Tool proposal",
                    )
                })?;
                Ok(SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    proposal,
                    intent: intent.clone(),
                })
            })
            .collect::<Result<Vec<_>, RuntimeDriverError>>()?;
        self.commit_action(
            journal,
            ids,
            ReducerAction::RecordHookIntentBatch {
                attempt_id: attempt_id.clone(),
                intents,
            },
            ledger_delta,
        )
    }

    fn advance_turn_step(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        planner: &mut dyn ToolPlanner,
        authorizer: &mut dyn ToolAuthorizer,
        approval: &mut dyn ApprovalPort,
        ids: &mut dyn RuntimeIds,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        if let Some(terminal) = journal
            .projection()
            .current_turn()
            .and_then(|turn| turn.terminal())
        {
            return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(terminal)));
        }
        let turn = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        let attempts = turn.attempts();
        let attempt = attempts
            .last()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        if !attempt.transport_ended() || attempt.outcome().is_none() {
            return self.fail_unconfirmed_provider_request(
                journal,
                ids,
                "Provider request ended without a confirmed response",
            );
        }

        match attempt.outcome().expect("checked above") {
            crate::ModelAttemptOutcome::Completed => {
                if attempt.tool_calls().is_empty() {
                    if attempt.assistant_items().is_empty() {
                        return Err(RuntimeDriverError::RecoveryCannotAdvance);
                    }
                    if let Some(step) = self.promote_pending_turn_guidance(journal, ids)? {
                        return Ok(step);
                    }
                    self.commit_action(journal, ids, ReducerAction::BeginTurnCommit, Vec::new())?;
                    self.commit_action(journal, ids, ReducerAction::CommitTurn, Vec::new())?;
                    return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                        TurnTerminalState::Committed,
                    )));
                }
                if attempt
                    .tool_calls()
                    .iter()
                    .any(crate::ToolCallState::has_unknown_effect_outcome)
                {
                    self.commit_action(journal, ids, ReducerAction::RequireRecovery, Vec::new())?;
                    return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                        TurnTerminalState::RecoveryRequired,
                    )));
                }
                if attempt
                    .tool_calls()
                    .iter()
                    .any(|tool_call| tool_call.committed_outcome().is_none())
                {
                    return Err(RuntimeDriverError::RecoveryCannotAdvance);
                }
                self.schedule_after_tool_batch(journal, planner, ids)?;
                if let Some(step) =
                    self.advance_tool_calls(journal, authorizer, approval, ids, false)?
                {
                    return Ok(step);
                }
                let stop_reason = journal
                    .projection()
                    .current_turn()
                    .filter(|turn| turn.latest_tool_cycle_is_settled())
                    .and_then(|turn| planner.continuation_stop_reason(turn));
                if let Some(reason) = stop_reason {
                    self.commit_action(
                        journal,
                        ids,
                        ReducerAction::FailTurn {
                            reason: Some(reason),
                        },
                        Vec::new(),
                    )?;
                    return Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                        TurnTerminalState::Failed,
                    )));
                }
                if let Some(step) = self.promote_pending_turn_guidance(journal, ids)? {
                    return Ok(step);
                }
                let context = self.context_compiler.compile_in_session(
                    journal.projection().context_epoch(),
                    journal.ledger(),
                    journal.inherited_session_ends(),
                )?;
                let next_attempt_id = self.next_attempt_id(ids)?;
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::StartModelAttempt {
                        attempt_id: next_attempt_id.clone(),
                    },
                    Vec::new(),
                )?;
                Ok(RuntimeStep::ProviderDispatch {
                    attempt_id: next_attempt_id.clone(),
                    request: ProviderRequest::Continue {
                        attempt_id: next_attempt_id,
                        context,
                    },
                })
            }
            crate::ModelAttemptOutcome::Incomplete => {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::FailTurn { reason: None },
                    Vec::new(),
                )?;
                Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                    TurnTerminalState::Failed,
                )))
            }
            crate::ModelAttemptOutcome::OutcomeUnknown => {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::FailTurn { reason: None },
                    Vec::new(),
                )?;
                Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                    TurnTerminalState::Failed,
                )))
            }
            crate::ModelAttemptOutcome::Cancelled => {
                self.request_turn_interrupt(journal, ids)?;
                self.settle_interrupt(journal, None, None, ids)
                    .map(RuntimeProgress::Terminal)
                    .map(RuntimeStep::Blocked)
            }
            crate::ModelAttemptOutcome::Refused | crate::ModelAttemptOutcome::Failed => {
                self.commit_action(
                    journal,
                    ids,
                    ReducerAction::FailTurn { reason: None },
                    Vec::new(),
                )?;
                Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                    TurnTerminalState::Failed,
                )))
            }
        }
    }

    fn promote_pending_turn_guidance(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
    ) -> Result<Option<RuntimeStep>, RuntimeDriverError> {
        let Some(guidance) = self.pending_guidance.clone() else {
            return Ok(None);
        };
        let turn = journal
            .projection()
            .current_turn()
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        if turn.id() != guidance.turn_id() {
            return Err(RuntimeDriverError::TurnGuidanceRejected(
                "the active Turn changed before guidance could be applied",
            ));
        }
        let tail = SemanticLedgerEntry::UserInputAccepted {
            turn_id: guidance.turn_id().clone(),
            source: TurnInputSource::User,
            input: guidance.text().to_owned(),
            attachments: Vec::new(),
        };
        let context = self.context_compiler.compile_with_turn_tail(
            journal.projection().context_epoch(),
            journal.ledger(),
            guidance.turn_id(),
            &tail,
            journal.inherited_session_ends(),
        )?;
        let attempt_id = self.next_attempt_id(ids)?;
        let expected_revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision,
                action: ReducerAction::AcceptTurnInputAndStartModelAttempt {
                    turn_id: guidance.turn_id().clone(),
                    attempt_id: attempt_id.clone(),
                },
            },
        )?;
        let commit = journal
            .commit_start_turn(
                guidance.command_id().clone(),
                expected_revision,
                reduction,
                vec![tail],
                guidance.consumption(),
            )
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "journal",
                source,
            })?;
        if matches!(
            commit,
            JournalCommit::Committed | JournalCommit::AlreadyCommitted
        ) {
            self.pending_guidance = None;
        }
        Ok(Some(RuntimeStep::ProviderDispatch {
            attempt_id: attempt_id.clone(),
            request: ProviderRequest::Continue {
                attempt_id,
                context,
            },
        }))
    }

    fn fail_unconfirmed_provider_request(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        reason: &'static str,
    ) -> Result<RuntimeStep, RuntimeDriverError> {
        let attempt = journal
            .projection()
            .current_attempt()
            .expect("an unconfirmed request has an open attempt")
            .clone();
        let terminal = attempt.terminal_detail().cloned().unwrap_or_else(|| {
            ProviderTerminal::unknown_lifecycle(reason)
                .expect("static request failure reasons are bounded")
        });
        if attempt.terminal_detail().is_none() {
            self.commit_action(
                journal,
                ids,
                ReducerAction::RecordProviderTerminalDetail {
                    attempt_id: attempt.id().clone(),
                    terminal: terminal.clone(),
                },
                Vec::new(),
            )?;
        }
        if !attempt.transport_ended() {
            self.commit_action(
                journal,
                ids,
                ReducerAction::RecordProviderTransportEnded {
                    attempt_id: attempt.id().clone(),
                },
                Vec::new(),
            )?;
        }
        if attempt.outcome().is_none() {
            self.commit_action(
                journal,
                ids,
                ReducerAction::RecordModelAttemptTerminal {
                    attempt_id: attempt.id().clone(),
                    outcome: terminal.outcome(),
                },
                Vec::new(),
            )?;
        }
        if journal
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.lifecycle() == crate::TurnLifecycle::Interrupting)
        {
            return self
                .settle_interrupt(journal, None, None, ids)
                .map(RuntimeProgress::Terminal)
                .map(RuntimeStep::Blocked);
        }
        self.commit_action(
            journal,
            ids,
            ReducerAction::FailTurn { reason: None },
            Vec::new(),
        )?;
        Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
            TurnTerminalState::Failed,
        )))
    }

    fn commit_tool_outcome(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: &ModelAttemptId,
        intent: &ToolIntent,
        turn_id: TurnId,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let expected_revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision,
                action: ReducerAction::CommitToolOutcome {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                },
            },
        )?;
        let outcome = match reduction.events() {
            [crate::ReducerEvent::ToolOutcomeCommitted { outcome, .. }] => outcome.clone(),
            _ => return Err(RuntimeDriverError::RecoveryCannotAdvance),
        };
        self.commit_reduction(
            journal,
            ids,
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id: attempt_id.clone(),
                tool_call_id: intent.tool_call_id().clone(),
                intent_digest: intent.digest().clone(),
                outcome,
            }],
        )
    }

    fn commit_tool_proposal_rejection(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        attempt_id: &ModelAttemptId,
        tool_call_id: &ToolCallId,
        message: String,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let turn_id = self.current_turn_id(journal)?;
        let expected_revision = journal.projection().revision();
        let proposal = journal
            .projection()
            .current_turn()
            .and_then(|turn| {
                turn.attempts()
                    .iter()
                    .find(|attempt| attempt.id() == attempt_id)
            })
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|call| call.tool_call_id() == tool_call_id)
            })
            .map(|call| call.proposal().clone())
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)?;
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision,
                action: ReducerAction::CommitToolProposalRejection {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    message,
                },
            },
        )?;
        let message = match reduction.events() {
            [crate::ReducerEvent::ToolProposalRejected { message, .. }] => message.clone(),
            _ => return Err(RuntimeDriverError::RecoveryCannotAdvance),
        };
        self.commit_reduction(
            journal,
            ids,
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::ToolProposalRejected {
                turn_id,
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal,
                message,
            }],
        )
    }

    fn commit_action(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        action: ReducerAction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let expected_revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision,
                action,
            },
        )?;
        self.commit_reduction(journal, ids, expected_revision, reduction, ledger_delta)
    }

    fn commit_start_turn_action(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        action: ReducerAction,
        ledger_delta: Vec<SemanticLedgerEntry>,
        consumption: Option<&InputConsumption>,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let expected_revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision,
                action,
            },
        )?;
        let command_id = ids
            .next_command_id()
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "ID source",
                source,
            })?;
        journal
            .commit_start_turn(
                command_id,
                expected_revision,
                reduction,
                ledger_delta,
                consumption,
            )
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "journal",
                source,
            })
    }

    fn commit_reduction(
        &mut self,
        journal: &mut dyn RuntimeJournal,
        ids: &mut dyn RuntimeIds,
        expected_revision: codepursuit_protocol::Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimeDriverError> {
        let command_id = ids
            .next_command_id()
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "ID source",
                source,
            })?;
        journal
            .commit(command_id, expected_revision, reduction, ledger_delta)
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "journal",
                source,
            })
    }

    fn current_turn_id(&self, journal: &dyn RuntimeJournal) -> Result<TurnId, RuntimeDriverError> {
        journal
            .projection()
            .current_turn()
            .map(|turn| turn.id().clone())
            .ok_or(RuntimeDriverError::RecoveryCannotAdvance)
    }

    fn next_attempt_id(
        &self,
        ids: &mut dyn RuntimeIds,
    ) -> Result<ModelAttemptId, RuntimeDriverError> {
        ids.next_attempt_id()
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "ID source",
                source,
            })
    }

    fn next_approval_id(&self, ids: &mut dyn RuntimeIds) -> Result<ApprovalId, RuntimeDriverError> {
        ids.next_approval_id()
            .map_err(|source| RuntimeDriverError::Port {
                boundary: "ID source",
                source,
            })
    }

    fn ensure_attempt_identity(
        &self,
        expected: &ModelAttemptId,
        actual: &ModelAttemptId,
    ) -> Result<(), RuntimeDriverError> {
        if expected == actual {
            Ok(())
        } else {
            Err(RuntimeDriverError::InvalidProviderSequence(
                "event attempt identity does not match the request",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContextFragmentContent, ProviderModelIdentity, ProviderRequestModels};

    fn request_models() -> ProviderRequestModels {
        ProviderRequestModels::new(
            ProviderModelIdentity::new("requested-a").unwrap(),
            Some(ProviderModelIdentity::new("reported-b").unwrap()),
        )
    }

    mod provider_output_observations {
        use super::*;
        use crate::{ProviderDiagnosticDisposition, ReducerEvent, UsageFinality, UsageSource};

        fn partial_events(
            attempt_id: &ModelAttemptId,
            unsafe_diagnostic: bool,
        ) -> Vec<ProviderEvent> {
            let item = AssistantItemId::new("partial-item").unwrap();
            let usage = ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(5),
                Some(2),
                None,
                None,
                Some(7),
            )
            .unwrap();
            let diagnostic = ProviderDiagnostic::new(
                "fixture.observation",
                if unsafe_diagnostic {
                    ProviderDiagnosticDisposition::RejectedUnsafe
                } else {
                    ProviderDiagnosticDisposition::Informational
                },
            )
            .unwrap();
            vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                    fragment: "partial café".to_owned(),
                },
                ProviderEvent::PublicReasoningDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                    fragment: "reasoning is not the observed body".to_owned(),
                },
                ProviderEvent::AssistantContinuation {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item,
                    continuation: AssistantContinuation::new("opaque-continuation".to_owned()),
                },
                ProviderEvent::UsageObserved {
                    attempt_id: attempt_id.clone(),
                    usage,
                },
                ProviderEvent::DiagnosticObserved {
                    attempt_id: attempt_id.clone(),
                    diagnostic,
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::abnormal_eof(),
                },
            ]
        }

        #[test]
        fn preflight_selects_only_safe_noncompleted_public_text() {
            let driver = RuntimeDriver::default();
            let attempt = ModelAttemptId::new("source-attempt").unwrap();
            let events = partial_events(&attempt, false);
            let safe = driver.preflight_provider_events(&attempt, &events).unwrap();
            assert_eq!(
                safe.observed_assistant_items,
                vec![(
                    AssistantItemId::new("partial-item").unwrap(),
                    "partial café".to_owned()
                ),]
            );
            assert!(safe.accepted_assistant_items.is_empty());
            assert_eq!(safe.terminal, ProviderTerminal::abnormal_eof());
            assert_eq!(safe.usage.len(), 1);
            let unsafe_batch = driver
                .preflight_provider_events(&attempt, &partial_events(&attempt, true))
                .unwrap();
            assert!(unsafe_batch.observed_assistant_items.is_empty());

            let mut completed = events;
            completed.truncate(completed.len() - 2);
            let item = AssistantItemId::new("partial-item").unwrap();
            completed.push(ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
            });
            completed.push(ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt.clone(),
                assistant_item_ids: vec![item],
                tool_call_ids: Vec::new(),
            });
            completed.push(ProviderEvent::TransportEnded {
                attempt_id: attempt.clone(),
            });
            completed.push(ProviderEvent::Terminal {
                attempt_id: attempt.clone(),
                terminal: ProviderTerminal::completed(),
            });
            let complete = driver
                .preflight_provider_events(&attempt, &completed)
                .unwrap();
            assert!(complete.observed_assistant_items.is_empty());
            assert_eq!(complete.accepted_assistant_items.len(), 1);
            let other_attempt = ModelAttemptId::new("wrong-attempt").unwrap();
            assert!(matches!(
                driver.preflight_provider_events(&other_attempt, &completed),
                Err(RuntimeDriverError::InvalidProviderSequence(_))
            ));
        }

        struct RecordingJournal {
            inner: TestJournal,
            fail: Option<(RuntimePortError, bool)>,
            batches: Vec<(Vec<ReducerEvent>, Vec<SemanticLedgerEntry>)>,
        }

        impl RuntimeJournal for RecordingJournal {
            fn projection(&self) -> &SessionState {
                self.inner.projection()
            }
            fn ledger(&self) -> &[SemanticLedgerEntry] {
                self.inner.ledger()
            }
            fn commit(
                &mut self,
                command_id: CommandId,
                expected_revision: codepursuit_protocol::Revision,
                reduction: Reduction,
                ledger_delta: Vec<SemanticLedgerEntry>,
            ) -> Result<JournalCommit, RuntimePortError> {
                self.batches
                    .push((reduction.events().to_vec(), ledger_delta.clone()));
                if let Some((error, applied)) = self.fail.take() {
                    if applied {
                        self.inner.commit(
                            command_id,
                            expected_revision,
                            reduction,
                            ledger_delta,
                        )?;
                    }
                    return Err(error);
                }
                self.inner
                    .commit(command_id, expected_revision, reduction, ledger_delta)
            }
        }

        fn journal() -> RecordingJournal {
            RecordingJournal {
                inner: TestJournal {
                    projection: SessionState::new(SessionId::new("observation-session").unwrap()),
                    ledger: Vec::new(),
                },
                fail: None,
                batches: Vec::new(),
            }
        }

        fn start(
            driver: &mut RuntimeDriver,
            journal: &mut RecordingJournal,
            ids: &mut BatchTestIds,
        ) -> ModelAttemptId {
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    journal,
                    ids,
                    TurnId::new("observation-turn").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("expected a Provider dispatch")
            };
            attempt_id
        }

        fn complete(
            driver: &mut RuntimeDriver,
            journal: &mut RecordingJournal,
            ids: &mut BatchTestIds,
            attempt: &ModelAttemptId,
            events: Vec<ProviderEvent>,
        ) -> Result<RuntimeStep, RuntimeDriverError> {
            driver.complete_provider_dispatch(
                journal,
                &mut BatchTestPlanner,
                &mut AllowBatchTools,
                &mut BatchApprovalScript::default(),
                ids,
                attempt.clone(),
                Ok(events),
            )
        }

        #[test]
        fn eof_and_unsafe_batches_commit_only_the_allowed_observation() {
            for unsafe_diagnostic in [false, true] {
                let mut journal = journal();
                let mut driver = RuntimeDriver::default();
                let mut ids = BatchTestIds::default();
                let attempt = start(&mut driver, &mut journal, &mut ids);
                journal.batches.clear();
                let result = complete(
                    &mut driver,
                    &mut journal,
                    &mut ids,
                    &attempt,
                    partial_events(&attempt, unsafe_diagnostic),
                )
                .unwrap();
                assert!(matches!(
                    result,
                    RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
                ));
                let state = journal.projection().current_attempt().unwrap();
                assert_eq!(
                    state.terminal_detail(),
                    Some(&ProviderTerminal::abnormal_eof())
                );
                assert_eq!(state.usage().len(), 1);
                assert!(state.assistant_items().is_empty());
                assert!(state.tool_calls().is_empty());
                assert_eq!(
                    state.provider_output_observation().is_some(),
                    !unsafe_diagnostic
                );
                assert_eq!(
                    journal
                        .ledger()
                        .iter()
                        .filter(|entry| matches!(
                            entry,
                            SemanticLedgerEntry::ProviderOutputObserved { .. }
                        ))
                        .count(),
                    if unsafe_diagnostic { 0 } else { 1 }
                );
            }
        }

        #[test]
        fn oversized_unfinished_items_are_omitted_with_complete_byte_counts() {
            for (keep_small, unsafe_diagnostic) in [(false, false), (true, false), (true, true)] {
                let mut journal = journal();
                let mut driver = RuntimeDriver::default();
                let mut ids = BatchTestIds::default();
                let attempt = start(&mut driver, &mut journal, &mut ids);
                let first = AssistantItemId::new("oversized-first").unwrap();
                let second = AssistantItemId::new("oversized-second").unwrap();
                let mut events = partial_events(&attempt, unsafe_diagnostic);
                if !keep_small {
                    events.retain(|event| {
                        !matches!(
                            event,
                            ProviderEvent::AssistantItemStarted { .. }
                                | ProviderEvent::AssistantTextDelta { .. }
                                | ProviderEvent::PublicReasoningDelta { .. }
                                | ProviderEvent::AssistantContinuation { .. }
                        )
                    });
                }
                events.splice(
                    0..0,
                    [
                        ProviderEvent::AssistantItemStarted {
                            attempt_id: attempt.clone(),
                            assistant_item_id: first.clone(),
                        },
                        ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt.clone(),
                            assistant_item_id: first.clone(),
                            fragment: "x".repeat(65_535),
                        },
                        ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt.clone(),
                            assistant_item_id: first.clone(),
                            fragment: "界!".to_owned(),
                        },
                        ProviderEvent::AssistantItemStarted {
                            attempt_id: attempt.clone(),
                            assistant_item_id: second.clone(),
                        },
                        ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt.clone(),
                            assistant_item_id: second.clone(),
                            fragment: "y".repeat(65_536),
                        },
                        ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt.clone(),
                            assistant_item_id: second,
                            fragment: "é".to_owned(),
                        },
                    ],
                );
                journal.batches.clear();
                let result =
                    complete(&mut driver, &mut journal, &mut ids, &attempt, events).unwrap();
                assert!(matches!(
                    result,
                    RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
                ));
                let state = journal.projection().current_attempt().unwrap();
                assert_eq!(
                    state.terminal_detail(),
                    Some(&ProviderTerminal::abnormal_eof())
                );
                assert_eq!(state.usage().len(), 1);
                assert_eq!(state.response_rejection(), None);
                assert!(state.assistant_items().is_empty());
                if unsafe_diagnostic {
                    assert!(state.provider_output_observation().is_none());
                    assert!(
                        !journal.batches.iter().flat_map(|(events, _)| events).any(
                            |event| matches!(event, ReducerEvent::ProviderOutputObserved { .. })
                        )
                    );
                    continue;
                }
                let metadata = state.provider_output_observation().unwrap();
                assert_eq!(metadata.omitted_items(), 2);
                assert_eq!(metadata.omitted_bytes(), 65_539 + 65_538);
                assert_eq!(metadata.items().len(), usize::from(keep_small));
                let observation = journal
                    .batches
                    .iter()
                    .flat_map(|(events, _)| events)
                    .find_map(|event| match event {
                        ReducerEvent::ProviderOutputObserved { observation, .. } => {
                            Some(observation)
                        }
                        _ => None,
                    })
                    .expect("the unfinished observation must be recorded");
                assert_eq!(&observation.metadata(), metadata);
                if keep_small {
                    assert_eq!(observation.items()[0].text(), "partial café");
                    assert_eq!(
                        observation.items()[0].observed_bytes(),
                        "partial café".len()
                    );
                } else {
                    assert!(observation.items().is_empty());
                }
            }
        }

        #[test]
        fn interrupted_partial_batch_retains_terminal_usage_and_one_observation() {
            let mut journal = journal();
            let mut driver = RuntimeDriver::default();
            let mut ids = BatchTestIds::default();
            let attempt = start(&mut driver, &mut journal, &mut ids);
            driver
                .request_turn_interrupt(&mut journal, &mut ids)
                .unwrap();
            journal.batches.clear();
            let result = complete(
                &mut driver,
                &mut journal,
                &mut ids,
                &attempt,
                partial_events(&attempt, false),
            )
            .unwrap();
            assert!(matches!(
                result,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Interrupted))
            ));
            let (events, ledger) = &journal.batches[0];
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, ReducerEvent::ProviderOutputObserved { .. }))
                    .count(),
                1
            );
            assert_eq!(ledger.len(), 1);
            assert!(
                matches!(&ledger[0], SemanticLedgerEntry::ProviderOutputObserved { attempt_id, .. } if attempt_id == &attempt)
            );
            let state = journal.projection().current_attempt().unwrap();
            assert_eq!(
                state.terminal_detail(),
                Some(&ProviderTerminal::abnormal_eof())
            );
            assert_eq!(state.usage().len(), 1);
            assert_eq!(state.diagnostics().len(), 1);
            assert_eq!(
                state.provider_output_observation().unwrap().items()[0].observed_bytes(),
                "partial café".len()
            );
            assert!(state.assistant_items().is_empty());
        }

        #[test]
        fn journal_errors_do_not_claim_an_observation_was_confirmed() {
            for (unknown, applied) in [(false, false), (true, false), (true, true)] {
                let mut journal = journal();
                let mut driver = RuntimeDriver::default();
                let mut ids = BatchTestIds::default();
                let attempt = start(&mut driver, &mut journal, &mut ids);
                let before = journal.projection().clone();
                let prior_ledger = journal.ledger().to_vec();
                journal.batches.clear();
                let error = if unknown {
                    RuntimePortError::with_kind(
                        RuntimePortErrorKind::CommitOutcomeUnknown {
                            command_id: CommandId::new("unknown-commit").unwrap(),
                        },
                        "acknowledgement unavailable",
                    )
                } else {
                    RuntimePortError::new("journal failed")
                };
                journal.fail = Some((error.clone(), applied));
                let result = complete(
                    &mut driver,
                    &mut journal,
                    &mut ids,
                    &attempt,
                    partial_events(&attempt, false),
                );
                assert_eq!(
                    result,
                    Err(RuntimeDriverError::Port {
                        boundary: "journal",
                        source: error
                    })
                );
                assert_eq!(journal.batches.len(), 1);
                assert!(
                    journal.batches[0]
                        .0
                        .iter()
                        .any(|event| matches!(event, ReducerEvent::ProviderOutputObserved { .. }))
                );
                assert!(matches!(
                    journal.batches[0].1.as_slice(),
                    [SemanticLedgerEntry::ProviderOutputObserved { .. }]
                ));
                if applied {
                    assert!(
                        journal
                            .projection()
                            .current_attempt()
                            .unwrap()
                            .provider_output_observation()
                            .is_some()
                    );
                } else {
                    assert_eq!(journal.projection(), &before);
                    assert_eq!(journal.ledger(), prior_ledger);
                }
            }
        }
    }

    #[test]
    fn provider_events_cannot_claim_the_owner_did_not_dispatch() {
        let driver = RuntimeDriver::default();
        let attempt_id = ModelAttemptId::new("unsent-claim").unwrap();
        let events = [
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::not_dispatched(),
            },
        ];
        assert!(matches!(
            driver.preflight_provider_events(&attempt_id, &events),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "Provider batch cannot assert an owner-local undispatched request"
            ))
        ));
    }

    #[test]
    fn records_response_capacity_rejection_after_validating_the_terminal() {
        let driver = RuntimeDriver::default();
        let attempt_id = ModelAttemptId::new("attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("assistant").unwrap();
        let events = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: "x".to_owned(),
            },
            ProviderEvent::AssistantContinuation {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                continuation: AssistantContinuation::new("r".repeat(MAX_RESPONSE_REPLAY_BYTES)),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        let preflight = driver
            .preflight_provider_events(&attempt_id, &events)
            .unwrap();
        assert_eq!(
            preflight.response_rejection,
            Some(ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: MAX_RESPONSE_REPLAY_BYTES + 1,
                limit_bytes: MAX_RESPONSE_REPLAY_BYTES,
            })
        );
        assert_eq!(
            preflight.terminal.outcome(),
            crate::ModelAttemptOutcome::Completed
        );
        let incomplete = &events[..events.len() - 1];
        assert!(matches!(
            driver.preflight_provider_events(&attempt_id, incomplete),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "Provider batch has no terminal outcome"
            ))
        ));
    }

    #[test]
    fn oversized_item_counts_utf8_and_validates_the_rest_of_the_batch() {
        use crate::ProviderDiagnosticDisposition;

        let driver = RuntimeDriver::default();
        let attempt_id = ModelAttemptId::new("item-capacity-attempt").unwrap();
        let first = AssistantItemId::new("item-first").unwrap();
        let second = AssistantItemId::new("item-second").unwrap();
        let mut events = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first.clone(),
            },
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first.clone(),
                fragment: "x".repeat(65_535),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second.clone(),
                fragment: "y".repeat(65_537),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first.clone(),
                fragment: "界".to_owned(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first.clone(),
                fragment: "!".to_owned(),
            },
            ProviderEvent::AssistantContinuation {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second.clone(),
                continuation: AssistantContinuation::new("r".repeat(MAX_RESPONSE_REPLAY_BYTES)),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first.clone(),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![first.clone(), second],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        let preflight = driver
            .preflight_provider_events(&attempt_id, &events)
            .unwrap();
        assert_eq!(
            preflight.response_rejection,
            Some(ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes: 65_539,
                limit_bytes: 65_536,
            })
        );
        assert!(preflight.accepted_assistant_items.is_empty());
        assert_eq!(preflight.terminal, ProviderTerminal::completed());

        let mut invalid_tail = events.clone();
        invalid_tail.insert(
            invalid_tail.len() - 3,
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first,
                fragment: "after finalization".to_owned(),
            },
        );
        assert!(matches!(
            driver.preflight_provider_events(&attempt_id, &invalid_tail),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "assistant text is empty or follows item finalization"
            ))
        ));
        let unsafe_diagnostic = ProviderDiagnostic::new(
            "fixture.unsafe",
            ProviderDiagnosticDisposition::RejectedUnsafe,
        )
        .unwrap();
        let mut unsafe_tail = events.clone();
        unsafe_tail.insert(
            unsafe_tail.len() - 2,
            ProviderEvent::DiagnosticObserved {
                attempt_id: attempt_id.clone(),
                diagnostic: unsafe_diagnostic,
            },
        );
        assert!(matches!(
            driver.preflight_provider_events(&attempt_id, &unsafe_tail),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "Completed Provider batch lacks a safe accepted proposal"
            ))
        ));
        events.pop();
        assert!(matches!(
            driver.preflight_provider_events(&attempt_id, &events),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "Provider batch has no terminal outcome"
            ))
        ));
    }

    #[test]
    fn response_capacity_is_independent_of_the_compiled_context_byte_budget() {
        let driver = RuntimeDriver::with_context_compiler(ContextCompiler::new(
            Vec::new(),
            crate::ContextBudget::new(16).unwrap(),
        ));
        let attempt_id = ModelAttemptId::new("attempt").unwrap();
        let first_id = AssistantItemId::new("assistant-first").unwrap();
        let second_id = AssistantItemId::new("assistant-second").unwrap();
        let mut events = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first_id.clone(),
            },
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first_id.clone(),
                fragment: "a".to_owned(),
            },
            ProviderEvent::AssistantContinuation {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first_id.clone(),
                continuation: AssistantContinuation::new("r".repeat(MAX_RESPONSE_REPLAY_BYTES - 8)),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second_id.clone(),
                fragment: "s".repeat(8),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: first_id.clone(),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: second_id.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![first_id, second_id],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id,
                terminal: ProviderTerminal::completed(),
            },
        ];

        let preflight = driver
            .preflight_provider_events(&events[0].attempt_id().clone(), &events)
            .unwrap();
        assert_eq!(
            preflight.response_rejection,
            Some(ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: MAX_RESPONSE_REPLAY_BYTES + 1,
                limit_bytes: MAX_RESPONSE_REPLAY_BYTES,
            })
        );

        if let ProviderEvent::AssistantContinuation { continuation, .. } = &mut events[3] {
            *continuation = AssistantContinuation::new("r".repeat(8));
        } else {
            panic!("fixture must contain its continuation");
        }
        let preflight = driver
            .preflight_provider_events(&events[0].attempt_id().clone(), &events)
            .unwrap();
        assert_eq!(preflight.response_rejection, None);
    }

    #[derive(Debug)]
    struct TestJournal {
        projection: SessionState,
        ledger: Vec<SemanticLedgerEntry>,
    }

    impl RuntimeJournal for TestJournal {
        fn projection(&self) -> &SessionState {
            &self.projection
        }

        fn ledger(&self) -> &[SemanticLedgerEntry] {
            &self.ledger
        }

        fn commit(
            &mut self,
            _command_id: codepursuit_protocol::CommandId,
            _expected_revision: codepursuit_protocol::Revision,
            reduction: Reduction,
            ledger_delta: Vec<SemanticLedgerEntry>,
        ) -> Result<JournalCommit, RuntimePortError> {
            self.projection = reduction.into_state();
            self.ledger.extend(ledger_delta);
            Ok(JournalCommit::Committed)
        }
    }

    mod dispatch_not_started_commit {
        use super::*;
        use crate::ReducerEvent;

        struct InjectJournal {
            inner: TestJournal,
            failure: Option<(RuntimePortError, bool)>,
            attempted: Vec<Vec<ReducerEvent>>,
        }

        impl RuntimeJournal for InjectJournal {
            fn projection(&self) -> &SessionState {
                self.inner.projection()
            }

            fn ledger(&self) -> &[SemanticLedgerEntry] {
                self.inner.ledger()
            }

            fn commit(
                &mut self,
                command_id: CommandId,
                expected_revision: codepursuit_protocol::Revision,
                reduction: Reduction,
                ledger_delta: Vec<SemanticLedgerEntry>,
            ) -> Result<JournalCommit, RuntimePortError> {
                self.attempted.push(reduction.events().to_vec());
                if let Some((error, apply)) = self.failure.take() {
                    if apply {
                        self.inner.commit(
                            command_id,
                            expected_revision,
                            reduction,
                            ledger_delta,
                        )?;
                    }
                    return Err(error);
                }
                self.inner
                    .commit(command_id, expected_revision, reduction, ledger_delta)
            }
        }

        fn journal() -> InjectJournal {
            InjectJournal {
                inner: TestJournal {
                    projection: SessionState::new(SessionId::new("not-started-session").unwrap()),
                    ledger: Vec::new(),
                },
                failure: None,
                attempted: Vec::new(),
            }
        }

        #[test]
        fn dispatch_not_started_preserves_empty_and_utf8_bounded_reasons() {
            let exact = format!("{}界", "x".repeat(1021));
            let over = format!("{}界suffix", "x".repeat(1022));
            for (detail, expected, truncated) in [
                (String::new(), String::new(), false),
                (exact.clone(), exact, false),
                (over, "x".repeat(1022), true),
            ] {
                let mut journal = journal();
                let mut driver = RuntimeDriver::default();
                let mut ids = BatchTestIds::default();
                let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                    .start_turn_step(
                        &mut journal,
                        &mut ids,
                        TurnId::new("not-started-turn").unwrap(),
                        "request",
                    )
                    .unwrap()
                else {
                    panic!("the Turn must create an attempt");
                };
                let error = driver
                    .complete_provider_dispatch(
                        &mut journal,
                        &mut BatchTestPlanner,
                        &mut AllowBatchTools,
                        &mut BatchApprovalScript::default(),
                        &mut ids,
                        attempt_id,
                        Err(RuntimePortError::with_kind(
                            RuntimePortErrorKind::ProviderDispatchNotStarted,
                            detail,
                        )),
                    )
                    .unwrap_err();
                assert!(matches!(
                    error,
                    RuntimeDriverError::Port {
                        boundary: "Provider send",
                        ..
                    }
                ));
                let attempt = journal.projection().current_attempt().unwrap();
                let fact = attempt.dispatch_not_started().unwrap();
                assert_eq!(fact.reason(), expected);
                assert_eq!(fact.truncated(), truncated);
                assert!(
                    fact.reason().len() <= crate::MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES
                );
                assert!(attempt.usage().is_empty());
                assert_eq!(attempt.outcome(), None);
            }
        }

        #[test]
        fn dispatch_not_started_commit_failures_preserve_the_journal_error() {
            for (unknown, applied) in [(false, false), (true, false), (true, true)] {
                let mut journal = journal();
                let mut driver = RuntimeDriver::default();
                let mut ids = BatchTestIds::default();
                let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                    .start_turn_step(
                        &mut journal,
                        &mut ids,
                        TurnId::new("not-started-commit-turn").unwrap(),
                        "request",
                    )
                    .unwrap()
                else {
                    panic!("the Turn must create an attempt");
                };
                let before = journal.projection().clone();
                let before_ledger = journal.ledger().to_vec();
                journal.attempted.clear();
                let source = if unknown {
                    RuntimePortError::with_kind(
                        RuntimePortErrorKind::CommitOutcomeUnknown {
                            command_id: CommandId::new("not-started-unknown").unwrap(),
                        },
                        "commit acknowledgement unavailable",
                    )
                } else {
                    RuntimePortError::new("commit failed")
                };
                journal.failure = Some((source.clone(), applied));
                let error = driver
                    .complete_provider_dispatch(
                        &mut journal,
                        &mut BatchTestPlanner,
                        &mut AllowBatchTools,
                        &mut BatchApprovalScript::default(),
                        &mut ids,
                        attempt_id,
                        Err(RuntimePortError::with_kind(
                            RuntimePortErrorKind::ProviderDispatchNotStarted,
                            "not sent",
                        )),
                    )
                    .unwrap_err();
                assert_eq!(
                    error,
                    RuntimeDriverError::Port {
                        boundary: "journal",
                        source
                    }
                );
                assert!(matches!(
                    journal.attempted.as_slice(),
                    [events] if matches!(events.as_slice(), [
                        ReducerEvent::ProviderDispatchNotStartedRecorded { .. },
                        ReducerEvent::TurnFailed { reason: None },
                    ])
                ));
                assert_eq!(journal.ledger(), before_ledger);
                if applied {
                    let attempt = journal.projection().current_attempt().unwrap();
                    assert_eq!(attempt.dispatch_not_started().unwrap().reason(), "not sent");
                    assert_eq!(
                        journal.projection().current_turn().unwrap().terminal(),
                        Some(crate::TurnTerminalState::Failed)
                    );
                } else {
                    assert_eq!(journal.projection(), &before);
                }
            }
        }
    }

    mod rejected_compaction_post_preflight {
        use super::*;
        use crate::{
            ContextBudget, ContextBudgetAssessment, ContextBudgetConsumer, ContextBudgetError,
            ContextReserveSource, ReducerEvent, UsageFinality, UsageSource,
        };
        use std::sync::Arc;

        const CANDIDATE_BUDGET: usize = 4_096;
        const ELAPSED_MILLIS: u64 = 37;

        struct RecordingJournal {
            inner: TestJournal,
            inherited_ends: Vec<usize>,
            events: Vec<ReducerEvent>,
            commands: Vec<CommandId>,
            commit_error: Option<RuntimePortError>,
        }

        impl RuntimeJournal for RecordingJournal {
            fn projection(&self) -> &SessionState {
                &self.inner.projection
            }

            fn ledger(&self) -> &[SemanticLedgerEntry] {
                &self.inner.ledger
            }

            fn inherited_session_ends(&self) -> &[usize] {
                &self.inherited_ends
            }

            fn commit(
                &mut self,
                command_id: CommandId,
                expected_revision: codepursuit_protocol::Revision,
                reduction: Reduction,
                ledger_delta: Vec<SemanticLedgerEntry>,
            ) -> Result<JournalCommit, RuntimePortError> {
                self.commands.push(command_id);
                if let Some(error) = self.commit_error.take() {
                    return Err(error);
                }
                assert_eq!(expected_revision, self.inner.projection.revision());
                self.events.extend_from_slice(reduction.events());
                self.inner.projection = reduction.into_state();
                self.inner.ledger.extend(ledger_delta);
                Ok(JournalCommit::Committed)
            }
        }

        fn seeded_journal(active_with_settled_tool: bool) -> RecordingJournal {
            let mut state = SessionState::new(SessionId::new("postflight-session").unwrap());
            let mut ledger = Vec::new();
            for index in 0..2 {
                let turn_id = TurnId::new(format!("postflight-turn-{index}")).unwrap();
                let attempt_id =
                    ModelAttemptId::new(format!("postflight-attempt-{index}")).unwrap();
                state = apply_test_action(
                    state,
                    ReducerAction::StartTurn {
                        turn_id: turn_id.clone(),
                    },
                );
                ledger.push(SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn_id.clone(),
                    source: TurnInputSource::User,
                    input: "seed request".to_owned(),
                    attachments: Vec::new(),
                });
                state = apply_test_action(
                    state,
                    ReducerAction::StartModelAttempt {
                        attempt_id: attempt_id.clone(),
                    },
                );
                if active_with_settled_tool && index == 1 {
                    let tool_call_id = ToolCallId::new("postflight-tool").unwrap();
                    let proposal =
                        ToolProposal::new(tool_call_id.clone(), "fixture.tool", "{}").unwrap();
                    state = apply_test_action(
                        state,
                        ReducerAction::RecordProviderBatch {
                            continuation_offer: None,
                            attempt_id: attempt_id.clone(),
                            observation: None,
                            assistant_items: Vec::new(),
                            proposals: vec![proposal.clone()],
                            usage: Vec::new(),
                            diagnostics: Vec::new(),
                            terminal: ProviderTerminal::completed(),
                        },
                    );
                    let message = "fixture rejection".to_owned();
                    state = apply_test_action(
                        state,
                        ReducerAction::CommitToolProposalRejection {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: tool_call_id.clone(),
                            message: message.clone(),
                        },
                    );
                    ledger.push(SemanticLedgerEntry::ToolProposalRejected {
                        turn_id,
                        attempt_id,
                        tool_call_id,
                        proposal,
                        message,
                    });
                } else {
                    let item_id = AssistantItemId::new(format!("postflight-item-{index}")).unwrap();
                    state = apply_test_action(
                        state,
                        ReducerAction::RecordProviderBatch {
                            continuation_offer: None,
                            attempt_id: attempt_id.clone(),
                            observation: None,
                            assistant_items: vec![
                                CommittedAssistantItem::new(item_id.clone(), "seed answer")
                                    .unwrap(),
                            ],
                            proposals: Vec::new(),
                            usage: Vec::new(),
                            diagnostics: Vec::new(),
                            terminal: ProviderTerminal::completed(),
                        },
                    );
                    ledger.push(SemanticLedgerEntry::FinalAssistantItemCommitted {
                        turn_id,
                        attempt_id,
                        assistant_item_id: item_id,
                        text: "seed answer".to_owned(),
                        continuation: None,
                    });
                    state = apply_test_action(state, ReducerAction::BeginTurnCommit);
                    state = apply_test_action(state, ReducerAction::CommitTurn);
                }
            }
            RecordingJournal {
                inner: TestJournal {
                    projection: state,
                    ledger,
                },
                inherited_ends: Vec::new(),
                events: Vec::new(),
                commands: Vec::new(),
                commit_error: None,
            }
        }

        #[test]
        fn compaction_distinguishes_reused_attempt_ids_after_a_fork() {
            let parent = seeded_journal(false);
            let mut child = seeded_journal(true);
            let inherited = parent.ledger().len();
            child.inherited_ends.push(inherited);
            child.inner.ledger.splice(..0, parent.inner.ledger);

            // Both sessions use the same two attempt IDs. Keep the child's
            // settled tool batch even when the parent has a matching ID.
            let (prepared, _) = RuntimeDriver::default()
                .prepare_context_compaction(&child, &mut TestIds, None)
                .unwrap();
            assert_eq!(
                prepared.covered_ledger_entries as usize,
                child.ledger().len() - 1
            );

            // A smaller request can end just before the child's first answer.
            let cut = inherited + 1;
            let limit = ContextCompiler::default()
                .compile_for_compaction(
                    ContextEpoch(0),
                    &child.ledger()[..cut],
                    CONTEXT_COMPACTION_PROMPT.to_owned(),
                    child.inherited_session_ends(),
                )
                .unwrap()
                .total_bytes();
            let compiler = ContextCompiler::new(Vec::new(), ContextBudget::new(limit).unwrap());
            let (prepared, _) = RuntimeDriver::with_context_compiler(compiler)
                .prepare_context_compaction(&child, &mut TestIds, None)
                .unwrap();
            assert_eq!(prepared.covered_ledger_entries as usize, cut);
        }

        fn usage(finality: UsageFinality) -> ProviderUsage {
            ProviderUsage::new(
                UsageSource::ProviderReported,
                finality,
                Some(321),
                Some(12),
                None,
                None,
                Some(333),
            )
            .unwrap()
        }

        fn completion(
            attempt_id: &ModelAttemptId,
            sizes: &[usize],
            observations: &[ProviderUsage],
        ) -> Vec<ProviderEvent> {
            let mut events = Vec::new();
            let mut item_ids = Vec::new();
            for (index, size) in sizes.iter().enumerate() {
                let item_id = AssistantItemId::new(format!("postflight-summary-{index}")).unwrap();
                events.push(ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item_id.clone(),
                });
                events.push(ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item_id.clone(),
                    fragment: "s".repeat(*size),
                });
                events.push(ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item_id.clone(),
                });
                item_ids.push(item_id);
            }
            events.push(ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: item_ids,
                tool_call_ids: Vec::new(),
            });
            events.extend(
                observations
                    .iter()
                    .cloned()
                    .map(|usage| ProviderEvent::UsageObserved {
                        attempt_id: attempt_id.clone(),
                        usage,
                    }),
            );
            events.push(ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            });
            events.push(ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            });
            events
        }

        fn oversized_completion(
            attempt_id: &ModelAttemptId,
            observations: &[ProviderUsage],
        ) -> Vec<ProviderEvent> {
            let mut events = completion(attempt_id, &[1], observations);
            let ProviderEvent::AssistantItemStarted {
                assistant_item_id, ..
            } = &events[0]
            else {
                unreachable!("completion starts an assistant item");
            };
            let assistant_item_id = assistant_item_id.clone();
            events.insert(
                2,
                ProviderEvent::AssistantContinuation {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id,
                    continuation: AssistantContinuation::new("r".repeat(MAX_RESPONSE_REPLAY_BYTES)),
                },
            );
            events
        }

        #[test]
        fn preflight_deduplicates_identical_diagnostics_without_hiding_distinct_or_unsafe() {
            use crate::ProviderDiagnosticDisposition::{
                IgnoredOptional, Informational, RejectedUnsafe,
            };

            let mut driver = RuntimeDriver::default();
            let attempt_id = ModelAttemptId::new("diagnostic-attempt").unwrap();
            let optional = ProviderDiagnostic::new("fixture.annotation", IgnoredOptional).unwrap();
            let other = ProviderDiagnostic::new("fixture.other", IgnoredOptional).unwrap();
            let informational =
                ProviderDiagnostic::new("fixture.annotation", Informational).unwrap();
            let unsafe_diagnostic =
                ProviderDiagnostic::new("fixture.annotation", RejectedUnsafe).unwrap();
            let observed = |diagnostic: ProviderDiagnostic| ProviderEvent::DiagnosticObserved {
                attempt_id: attempt_id.clone(),
                diagnostic,
            };
            let mut events = completion(&attempt_id, &[1], &[]);
            events.splice(
                0..0,
                [
                    optional.clone(),
                    other.clone(),
                    optional.clone(),
                    informational.clone(),
                    other.clone(),
                ]
                .into_iter()
                .map(observed),
            );
            let preflight = driver
                .preflight_provider_events(&attempt_id, &events)
                .unwrap();
            assert_eq!(
                preflight.diagnostics,
                [optional.clone(), other, informational]
            );

            let mut wrong_identity = events.clone();
            wrong_identity.insert(
                1,
                ProviderEvent::DiagnosticObserved {
                    attempt_id: ModelAttemptId::new("wrong-diagnostic-attempt").unwrap(),
                    diagnostic: optional,
                },
            );
            assert!(matches!(
                driver.preflight_provider_events(&attempt_id, &wrong_identity),
                Err(RuntimeDriverError::InvalidProviderSequence(
                    "event attempt identity does not match the request"
                ))
            ));

            let before_terminal = events.len() - 2;
            events.splice(
                before_terminal..before_terminal,
                [unsafe_diagnostic.clone(), unsafe_diagnostic]
                    .into_iter()
                    .map(observed),
            );
            assert!(matches!(
                driver.preflight_provider_events(&attempt_id, &events),
                Err(RuntimeDriverError::InvalidProviderSequence(
                    "Completed Provider batch lacks a safe accepted proposal"
                ))
            ));

            let mut journal = seeded_journal(false);
            let mut ids = BatchTestIds::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("distinct-diagnostics-turn").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("the turn must dispatch");
            };
            let distinct = (0..33)
                .map(|index| {
                    ProviderDiagnostic::new(format!("fixture.distinct.{index}"), IgnoredOptional)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            let mut distinct_events = completion(&attempt_id, &[1], &[]);
            distinct_events.splice(
                0..0,
                distinct
                    .iter()
                    .cloned()
                    .map(|diagnostic| ProviderEvent::DiagnosticObserved {
                        attempt_id: attempt_id.clone(),
                        diagnostic,
                    }),
            );
            assert_eq!(
                driver
                    .preflight_provider_events(&attempt_id, &distinct_events)
                    .unwrap()
                    .diagnostics,
                distinct
            );
            assert!(matches!(
                driver.complete_provider_dispatch(
                    &mut journal,
                    &mut BatchTestPlanner,
                    &mut AllowBatchTools,
                    &mut BatchApprovalScript::default(),
                    &mut ids,
                    attempt_id,
                    Ok(distinct_events),
                ),
                Err(RuntimeDriverError::Reducer(
                    ReducerError::ProviderDiagnosticLimitExceeded
                ))
            ));
        }

        #[test]
        fn failed_compaction_never_records_partial_summary_as_provider_output() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let attempt_id = prepared.attempt_id().clone();
            let item_id = AssistantItemId::new("unfinished-summary").unwrap();
            let events = vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item_id.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item_id,
                    fragment: "unfinished summary".to_owned(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::abnormal_eof().with_models(request_models()),
                },
            ];
            let previous_ledger = journal.ledger().to_vec();
            let result = driver.complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                Ok(events),
                None,
                Some(ELAPSED_MILLIS),
            );
            assert_eq!(
                result,
                Err(RuntimeDriverError::ContextCompactionTerminal(
                    ProviderTerminal::abnormal_eof().with_models(request_models()),
                ))
            );
            assert_eq!(journal.ledger(), previous_ledger);
            assert!(
                journal
                    .events
                    .iter()
                    .all(|event| !matches!(event, ReducerEvent::ProviderOutputObserved { .. }))
            );
            assert!(matches!(
                journal.events.last(),
                Some(ReducerEvent::FailedContextCompactionRecorded {
                    attempt_id: recorded,
                    models: Some(models),
                    rejection: ContextCompactionRejection::AbnormalTerminal,
                    usage,
                    ..
                }) if recorded == &attempt_id && models == &request_models() && usage.is_empty()
            ));
        }

        #[test]
        fn oversized_compaction_records_observed_usage_and_preserves_summary() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let attempt_id = prepared.attempt_id().clone();
            let observations = vec![usage(UsageFinality::Final)];
            let events = oversized_completion(&attempt_id, &observations);
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();
            let rejection = ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: MAX_RESPONSE_REPLAY_BYTES + 1,
                limit_bytes: MAX_RESPONSE_REPLAY_BYTES,
            };
            assert_eq!(
                driver.complete_context_compaction(
                    &mut journal,
                    &mut ids,
                    prepared,
                    Ok(events),
                    None,
                    Some(ELAPSED_MILLIS),
                ),
                Err(RuntimeDriverError::ResponseRejected(rejection))
            );
            assert_recorded_rejection(
                &journal,
                &before,
                &ledger,
                &attempt_id,
                ContextCompactionRejection::ResponseRejected(rejection),
                &observations,
            );
        }

        #[test]
        fn missing_terminal_after_capacity_limit_keeps_unknown_semantics() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("capacity-bad-terminal").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("the turn must dispatch");
            };
            let mut events = oversized_completion(&attempt_id, &[usage(UsageFinality::Final)]);
            assert!(matches!(events.pop(), Some(ProviderEvent::Terminal { .. })));
            let result = driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut BatchTestPlanner,
                    &mut AllowBatchTools,
                    &mut BatchApprovalScript::default(),
                    &mut ids,
                    attempt_id,
                    Ok(events),
                )
                .unwrap();
            assert!(matches!(
                result,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
            ));
            let attempt = journal.projection().current_attempt().unwrap();
            assert_eq!(
                attempt.outcome(),
                Some(crate::ModelAttemptOutcome::OutcomeUnknown)
            );
            assert_eq!(attempt.response_rejection(), None);
            assert!(
                matches!(attempt.terminal_detail().and_then(ProviderTerminal::cause),
                Some(crate::ProviderTerminalCause::UnknownLifecycle(reason))
                    if reason.as_str() == "Provider batch has no terminal outcome")
            );
            assert!(attempt.usage().is_empty());
        }

        #[test]
        fn missing_terminal_after_single_item_limit_keeps_unknown_semantics() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("item-capacity-bad-terminal").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("the turn must dispatch");
            };
            let mut events = completion(&attempt_id, &[65_537], &[usage(UsageFinality::Final)]);
            assert!(matches!(events.pop(), Some(ProviderEvent::Terminal { .. })));
            let result = driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut BatchTestPlanner,
                    &mut AllowBatchTools,
                    &mut BatchApprovalScript::default(),
                    &mut ids,
                    attempt_id,
                    Ok(events),
                )
                .unwrap();
            assert!(matches!(
                result,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
            ));
            let attempt = journal.projection().current_attempt().unwrap();
            assert_eq!(
                attempt.outcome(),
                Some(crate::ModelAttemptOutcome::OutcomeUnknown)
            );
            assert_eq!(attempt.response_rejection(), None);
            assert!(matches!(
                attempt.terminal_detail().and_then(ProviderTerminal::cause),
                Some(crate::ProviderTerminalCause::UnknownLifecycle(reason))
                    if reason.as_str() == "Provider batch has no terminal outcome"
            ));
            assert!(attempt.usage().is_empty());
        }

        #[test]
        fn direct_follow_up_receives_the_previous_response_rejection() {
            let mut journal = seeded_journal(false);
            let mut ids = BatchTestIds::default();
            let mut driver = RuntimeDriver::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("direct-rejected-turn").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("the turn must dispatch");
            };
            let events = oversized_completion(&attempt_id, &[usage(UsageFinality::Final)]);
            let result = driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut BatchTestPlanner,
                    &mut AllowBatchTools,
                    &mut BatchApprovalScript::default(),
                    &mut ids,
                    attempt_id,
                    Ok(events),
                )
                .unwrap();
            assert!(matches!(
                result,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
            ));
            let rejection_index = journal
                .ledger()
                .iter()
                .position(|entry| {
                    matches!(
                        entry,
                        SemanticLedgerEntry::ProviderResponseRejectionRecorded { .. }
                    )
                })
                .unwrap() as u64;
            let RuntimeStep::ProviderDispatch {
                request: ProviderRequest::Start { context, .. },
                ..
            } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("direct-follow-up-turn").unwrap(),
                    "continue",
                )
                .unwrap()
            else {
                panic!("the follow-up must dispatch");
            };
            assert!(context.fragments().iter().any(|fragment| {
                fragment.source() == &crate::ContextFragmentSource::LedgerEntry(rejection_index)
                    && fragment.kind() == crate::ContextFragmentKind::AgentInstruction
                    && matches!(fragment.content(), ContextFragmentContent::Text(text)
                        if text.contains("previous Provider response completed")
                            && text.contains("did not accept"))
            }));
        }

        #[test]
        fn rejected_batch_preserves_unknown_journal_commit_result() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("capacity-journal-error").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("the turn must dispatch");
            };
            let events = oversized_completion(&attempt_id, &[usage(UsageFinality::Final)]);
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();
            journal.events.clear();
            journal.commands.clear();
            let source = RuntimePortError::with_kind(
                RuntimePortErrorKind::CommitOutcomeUnknown {
                    command_id: CommandId::new("summary-command").unwrap(),
                },
                "fixture commit outcome is unknown",
            );
            journal.commit_error = Some(source.clone());
            let error = driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut BatchTestPlanner,
                    &mut AllowBatchTools,
                    &mut BatchApprovalScript::default(),
                    &mut ids,
                    attempt_id,
                    Ok(events),
                )
                .unwrap_err();
            assert_eq!(
                error,
                RuntimeDriverError::Port {
                    boundary: "journal",
                    source
                }
            );
            assert_eq!(journal.commands.len(), 1);
            assert!(journal.events.is_empty());
            assert_eq!(journal.projection(), &before);
            assert_eq!(journal.ledger(), ledger);
        }

        #[test]
        fn single_item_rejection_propagates_journal_commit_errors() {
            for unknown in [false, true] {
                let mut journal = seeded_journal(false);
                let mut ids = TestIds;
                let mut driver = RuntimeDriver::default();
                let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                    .start_turn_step(
                        &mut journal,
                        &mut ids,
                        TurnId::new("single-item-journal-error").unwrap(),
                        "request",
                    )
                    .unwrap()
                else {
                    panic!("the turn must dispatch");
                };
                let events = completion(&attempt_id, &[65_537], &[usage(UsageFinality::Final)]);
                let before = journal.projection().clone();
                let ledger = journal.ledger().to_vec();
                journal.events.clear();
                journal.commands.clear();
                let source = if unknown {
                    RuntimePortError::with_kind(
                        RuntimePortErrorKind::CommitOutcomeUnknown {
                            command_id: CommandId::new("item-commit-unknown").unwrap(),
                        },
                        "fixture commit outcome is unknown",
                    )
                } else {
                    RuntimePortError::new("fixture journal commit failed")
                };
                journal.commit_error = Some(source.clone());
                assert_eq!(
                    driver.complete_provider_dispatch(
                        &mut journal,
                        &mut BatchTestPlanner,
                        &mut AllowBatchTools,
                        &mut BatchApprovalScript::default(),
                        &mut ids,
                        attempt_id,
                        Ok(events),
                    ),
                    Err(RuntimeDriverError::Port {
                        boundary: "journal",
                        source,
                    })
                );
                assert_eq!(journal.commands.len(), 1);
                assert!(journal.events.is_empty());
                assert_eq!(journal.projection(), &before);
                assert_eq!(journal.ledger(), ledger);
            }
        }

        #[test]
        fn rejected_response_during_interrupt_is_settled_in_one_batch() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("capacity-interrupt").unwrap(),
                    "request",
                )
                .unwrap()
            else {
                panic!("the turn must dispatch");
            };
            driver
                .request_turn_interrupt(&mut journal, &mut ids)
                .unwrap();
            journal.events.clear();
            journal.commands.clear();
            let observations = vec![usage(UsageFinality::Final)];
            let events = oversized_completion(&attempt_id, &observations);
            let result = driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut BatchTestPlanner,
                    &mut AllowBatchTools,
                    &mut BatchApprovalScript::default(),
                    &mut ids,
                    attempt_id,
                    Ok(events),
                )
                .unwrap();
            assert!(matches!(
                result,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Interrupted))
            ));
            assert_eq!(journal.commands.len(), 1);
            assert!(matches!(
                journal.events.last(),
                Some(ReducerEvent::TurnInterrupted)
            ));
            let attempt = journal.projection().current_attempt().unwrap();
            assert_eq!(
                attempt.outcome(),
                Some(crate::ModelAttemptOutcome::Completed)
            );
            assert_eq!(attempt.usage(), observations.as_slice());
            assert!(attempt.response_rejection().is_some());
        }

        fn assert_recorded_rejection(
            journal: &RecordingJournal,
            before: &SessionState,
            ledger: &[SemanticLedgerEntry],
            attempt_id: &ModelAttemptId,
            expected_rejection: ContextCompactionRejection,
            expected_usage: &[ProviderUsage],
        ) {
            assert_eq!(journal.events.len(), 1, "one rejection must be recorded");
            assert!(matches!(
                journal.events.as_slice(),
                [ReducerEvent::FailedContextCompactionRecorded {
                    attempt_id: recorded_attempt,
                    rejection,
                    usage,
                    elapsed_millis: Some(ELAPSED_MILLIS),
                    ..
                }] if recorded_attempt == attempt_id
                    && *rejection == expected_rejection
                    && usage == expected_usage
            ));
            assert_eq!(journal.commands.len(), 1);
            assert_eq!(journal.projection().revision().0, before.revision().0 + 1);
            assert_eq!(journal.projection().context_epoch(), before.context_epoch());
            assert_eq!(
                journal.projection().compacted_ledger_entries(),
                before.compacted_ledger_entries()
            );
            assert_eq!(journal.projection().current_turn(), before.current_turn());
            assert_eq!(journal.ledger(), ledger);
        }

        #[test]
        fn merged_summary_over_limit_records_usage_after_preflight() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let attempt_id = prepared.attempt_id().clone();
            let observations = vec![usage(UsageFinality::Final)];
            let events = completion(&attempt_id, &[32_768, 32_768], &observations);
            let preflight = driver
                .preflight_provider_events(&attempt_id, &events)
                .unwrap();
            assert_eq!(preflight.accepted_assistant_items.len(), 2);
            assert!(
                preflight
                    .accepted_assistant_items
                    .iter()
                    .all(|item| item.text().len() == 32_768)
            );
            assert_eq!(preflight.usage, observations);
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();
            let error = driver
                .complete_context_compaction(
                    &mut journal,
                    &mut ids,
                    prepared,
                    Ok(events),
                    None,
                    Some(ELAPSED_MILLIS),
                )
                .unwrap_err();
            assert_eq!(
                error,
                RuntimeDriverError::Context(ContextError::FragmentTooLarge {
                    observed: 65_538,
                    maximum: 65_536,
                })
            );
            assert_recorded_rejection(
                &journal,
                &before,
                &ledger,
                &attempt_id,
                ContextCompactionRejection::SummaryTooLarge,
                &observations,
            );
        }

        #[test]
        fn single_oversized_item_records_compaction_rejection_and_usage() {
            let mut journal = seeded_journal(false);
            let mut ids = TestIds;
            let mut driver = RuntimeDriver::default();
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let attempt_id = prepared.attempt_id().clone();
            let observations = vec![usage(UsageFinality::Final)];
            let events = completion(&attempt_id, &[65_537], &observations);
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();
            let rejection = ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes: 65_537,
                limit_bytes: 65_536,
            };
            assert_eq!(
                driver.complete_context_compaction(
                    &mut journal,
                    &mut ids,
                    prepared,
                    Ok(events),
                    None,
                    Some(ELAPSED_MILLIS),
                ),
                Err(RuntimeDriverError::ResponseRejected(rejection))
            );
            assert_recorded_rejection(
                &journal,
                &before,
                &ledger,
                &attempt_id,
                ContextCompactionRejection::ResponseRejected(rejection),
                &observations,
            );
        }

        #[derive(Clone, Copy)]
        enum CandidateEntry {
            Ordinary,
            Prospective,
            Guidance,
        }

        #[derive(Clone, Copy)]
        enum BudgetKind {
            Bytes,
            Tokens,
        }

        #[derive(Debug)]
        struct ByteCountAsTokens;

        impl ContextBudgetConsumer for ByteCountAsTokens {
            fn assess(
                &self,
                context: &CompiledContext,
            ) -> Result<ContextBudgetAssessment, ContextBudgetError> {
                Ok(ContextBudgetAssessment::new(
                    context.total_bytes() as u64,
                    Some(CANDIDATE_BUDGET as u64),
                    None,
                    ContextReserveSource::Unknown,
                    None,
                    0,
                    false,
                ))
            }
        }

        fn candidate_budget_case(entry: CandidateEntry, budget: BudgetKind) {
            let mut journal = seeded_journal(matches!(entry, CandidateEntry::Guidance));
            let compiler =
                ContextCompiler::new(Vec::new(), ContextBudget::new(CANDIDATE_BUDGET).unwrap());
            let compiler = match budget {
                BudgetKind::Bytes => compiler,
                BudgetKind::Tokens => compiler.with_budget_consumer(Arc::new(ByteCountAsTokens)),
            };
            let mut driver = RuntimeDriver::with_context_compiler(compiler);
            let turn_id = match entry {
                CandidateEntry::Guidance => {
                    journal.projection().current_turn().unwrap().id().clone()
                }
                _ => TurnId::new("postflight-pending-turn").unwrap(),
            };
            let input = UserInput::from("pending input for the candidate context");
            if matches!(entry, CandidateEntry::Guidance) {
                driver
                    .admit_turn_guidance(
                        &journal,
                        CommandId::new("postflight-guidance-command").unwrap(),
                        turn_id.clone(),
                        input.text.clone(),
                    )
                    .unwrap();
            }
            let pending_guidance = driver.pending_turn_guidance().cloned();
            let mut ids = TestIds;
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let attempt_id = prepared.attempt_id().clone();
            let observations = vec![usage(UsageFinality::Final)];
            let events = completion(&attempt_id, &[CANDIDATE_BUDGET], &observations);
            assert_eq!(
                driver
                    .preflight_provider_events(&attempt_id, &events)
                    .unwrap()
                    .usage,
                observations
            );

            let epoch = ContextEpoch(journal.projection().context_epoch().0 + 1);
            let mut candidate = journal.ledger().to_vec();
            candidate.push(SemanticLedgerEntry::ContextSummaryCommitted {
                summary: ContextSummary::new(
                    epoch,
                    prepared.covered_ledger_entries,
                    "s".repeat(CANDIDATE_BUDGET),
                )
                .unwrap(),
            });
            let tail = SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn_id.clone(),
                source: TurnInputSource::User,
                input: input.text.clone(),
                attachments: Vec::new(),
            };
            let measuring_compiler = ContextCompiler::default();
            let measured = match entry {
                CandidateEntry::Ordinary => measuring_compiler.compile(epoch, &candidate),
                CandidateEntry::Prospective => {
                    measuring_compiler.compile_with_tail(epoch, &candidate, &tail)
                }
                CandidateEntry::Guidance => measuring_compiler.compile_with_turn_tail(
                    epoch,
                    &candidate,
                    &turn_id,
                    &tail,
                    &[],
                ),
            }
            .unwrap();
            let required = measured.total_bytes();
            assert!(required > CANDIDATE_BUDGET);
            if !matches!(entry, CandidateEntry::Ordinary) {
                assert!(measured.fragments().iter().any(|fragment| matches!(
                    fragment.content(),
                    ContextFragmentContent::Text(text)
                        | ContextFragmentContent::UserInput { text, .. } if text == &input.text
                )));
            }
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();
            let prospective = match entry {
                CandidateEntry::Prospective => Some((&turn_id, &input)),
                _ => None,
            };
            let error = driver
                .complete_context_compaction(
                    &mut journal,
                    &mut ids,
                    prepared,
                    Ok(events),
                    prospective,
                    Some(ELAPSED_MILLIS),
                )
                .unwrap_err();
            let expected = match budget {
                BudgetKind::Bytes => ContextError::BudgetExceeded {
                    required,
                    available: CANDIDATE_BUDGET,
                },
                BudgetKind::Tokens => ContextError::TokenBudgetExceeded {
                    required: required as u64,
                    available: (CANDIDATE_BUDGET - CANDIDATE_BUDGET / 10) as u64,
                },
            };
            assert_eq!(error, RuntimeDriverError::Context(expected));
            assert_recorded_rejection(
                &journal,
                &before,
                &ledger,
                &attempt_id,
                ContextCompactionRejection::CandidateContextBudgetExceeded,
                &observations,
            );
            assert_eq!(driver.pending_turn_guidance(), pending_guidance.as_ref());
        }

        #[test]
        fn ordinary_candidate_byte_budget_records_usage() {
            candidate_budget_case(CandidateEntry::Ordinary, BudgetKind::Bytes);
        }

        #[test]
        fn prospective_candidate_byte_budget_records_usage() {
            candidate_budget_case(CandidateEntry::Prospective, BudgetKind::Bytes);
        }

        #[test]
        fn guidance_candidate_byte_budget_records_usage() {
            candidate_budget_case(CandidateEntry::Guidance, BudgetKind::Bytes);
        }

        #[test]
        fn ordinary_candidate_token_budget_records_usage() {
            candidate_budget_case(CandidateEntry::Ordinary, BudgetKind::Tokens);
        }

        #[test]
        fn prospective_candidate_token_budget_records_usage() {
            candidate_budget_case(CandidateEntry::Prospective, BudgetKind::Tokens);
        }

        #[test]
        fn guidance_candidate_token_budget_records_usage() {
            candidate_budget_case(CandidateEntry::Guidance, BudgetKind::Tokens);
        }

        #[test]
        fn candidate_non_budget_error_does_not_record_a_rejection() {
            let mut journal = seeded_journal(false);
            let mut driver = RuntimeDriver::default();
            let mut ids = TestIds;
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let events = completion(
                prepared.attempt_id(),
                &[128],
                &[usage(UsageFinality::Final)],
            );
            let turn_id = TurnId::new("postflight-oversized-input-turn").unwrap();
            let input = UserInput::from("i".repeat(65_537));
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();

            assert_eq!(
                driver
                    .complete_context_compaction(
                        &mut journal,
                        &mut ids,
                        prepared,
                        Ok(events),
                        Some((&turn_id, &input)),
                        Some(ELAPSED_MILLIS),
                    )
                    .unwrap_err(),
                RuntimeDriverError::Context(ContextError::FragmentTooLarge {
                    observed: 65_537,
                    maximum: 65_536,
                })
            );
            assert!(journal.events.is_empty());
            assert!(journal.commands.is_empty());
            assert_eq!(journal.projection(), &before);
            assert_eq!(journal.ledger(), ledger.as_slice());
        }

        fn unknown_commit_outcome_is_returned(merged_summary: bool) {
            let mut journal = seeded_journal(false);
            let command_id = CommandId::new("summary-command").unwrap();
            let source = RuntimePortError::with_kind(
                RuntimePortErrorKind::CommitOutcomeUnknown {
                    command_id: command_id.clone(),
                },
                "fixture commit outcome is unknown",
            );
            journal.commit_error = Some(source.clone());
            let compiler = if merged_summary {
                ContextCompiler::default()
            } else {
                ContextCompiler::new(Vec::new(), ContextBudget::new(CANDIDATE_BUDGET).unwrap())
            };
            let mut driver = RuntimeDriver::with_context_compiler(compiler);
            let mut ids = TestIds;
            let (prepared, _) = driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap();
            let sizes: &[usize] = if merged_summary {
                &[32_768, 32_768]
            } else {
                &[CANDIDATE_BUDGET]
            };
            let events = completion(prepared.attempt_id(), sizes, &[usage(UsageFinality::Final)]);
            let before = journal.projection().clone();
            let ledger = journal.ledger().to_vec();
            let error = driver
                .complete_context_compaction(
                    &mut journal,
                    &mut ids,
                    prepared,
                    Ok(events),
                    None,
                    Some(ELAPSED_MILLIS),
                )
                .unwrap_err();
            assert_eq!(
                error,
                RuntimeDriverError::Port {
                    boundary: "journal",
                    source,
                }
            );
            assert_eq!(journal.commands, vec![command_id]);
            assert!(journal.events.is_empty());
            assert_eq!(journal.projection(), &before);
            assert_eq!(journal.ledger(), ledger.as_slice());
        }

        #[test]
        fn merged_summary_preserves_unknown_commit_identity() {
            unknown_commit_outcome_is_returned(true);
        }

        #[test]
        fn candidate_budget_preserves_unknown_commit_identity() {
            unknown_commit_outcome_is_returned(false);
        }
    }

    #[test]
    fn goal_turn_sends_accepted_objective_without_user_input_fragment() {
        let mut journal = TestJournal {
            projection: SessionState::new(SessionId::new("goal-session").unwrap()),
            ledger: Vec::new(),
        };
        let mut ids = TestIds;
        let turn_id = TurnId::new("goal-turn").unwrap();
        let objective = "complete the requested implementation";

        let RuntimeStep::ProviderDispatch {
            request: ProviderRequest::Start { context, .. },
            ..
        } = RuntimeDriver::default()
            .start_goal_turn_step(&mut journal, &mut ids, turn_id.clone(), objective)
            .unwrap()
        else {
            panic!("a Goal turn starts a Provider request");
        };

        let goal_input = context
            .fragments()
            .iter()
            .find(|fragment| fragment.kind() == crate::ContextFragmentKind::LocalAction)
            .expect("the accepted Goal objective must drive native input");
        assert!(matches!(
            goal_input.content(),
            ContextFragmentContent::Text(text) if text == objective && !text.trim().is_empty()
        ));
        assert!(
            context
                .fragments()
                .iter()
                .all(|fragment| fragment.kind() != crate::ContextFragmentKind::UserInput)
        );
        assert!(matches!(
            journal.ledger.last(),
            Some(SemanticLedgerEntry::UserInputAccepted {
                turn_id: accepted_turn,
                source: TurnInputSource::Goal,
                input,
                attachments,
            }) if accepted_turn == &turn_id && input == objective && attachments.is_empty()
        ));
    }

    #[test]
    fn queued_start_rejects_a_journal_without_atomic_queue_support() {
        let session_id = codepursuit_protocol::SessionId::new("queued-journal-session").unwrap();
        let mut journal = TestJournal {
            projection: SessionState::new(session_id),
            ledger: Vec::new(),
        };
        let before = journal.projection.clone();
        let mut ids = TestIds;
        let result = RuntimeDriver::default().start_queued_turn_step(
            &mut journal,
            &mut ids,
            codepursuit_protocol::TurnId::new("queued-journal-turn").unwrap(),
            "queued input",
            "queue-1",
        );
        assert!(matches!(
            result,
            Err(RuntimeDriverError::Port { boundary: "journal", source })
                if source.detail().contains("cannot atomically consume")
        ));
        assert_eq!(journal.projection, before);
        assert!(journal.ledger.is_empty());
    }

    #[derive(Debug, Default)]
    struct TestIds;

    impl RuntimeIds for TestIds {
        fn next_command_id(&mut self) -> Result<codepursuit_protocol::CommandId, RuntimePortError> {
            Ok(codepursuit_protocol::CommandId::new("summary-command").unwrap())
        }

        fn next_attempt_id(&mut self) -> Result<ModelAttemptId, RuntimePortError> {
            Ok(ModelAttemptId::new("summary-attempt").unwrap())
        }

        fn next_approval_id(
            &mut self,
        ) -> Result<codepursuit_protocol::ApprovalId, RuntimePortError> {
            Ok(codepursuit_protocol::ApprovalId::new("summary-approval").unwrap())
        }
    }

    fn apply_test_action(state: SessionState, action: ReducerAction) -> SessionState {
        reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap()
        .into_state()
    }

    fn reads_then_answer(count: usize) -> impl ProviderPort {
        struct ReadsThenAnswer(usize);

        impl ProviderPort for ReadsThenAnswer {
            fn send(
                &mut self,
                request: ProviderRequest,
            ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
                if self.0 == 0 {
                    return TerminalBatchProvider.send(request);
                }
                self.0 -= 1;
                let attempt_id = request.attempt_id().clone();
                let item = AssistantItemId::new(format!("native-{}", self.0)).unwrap();
                let call = ToolCallId::new(format!("read-{}", self.0)).unwrap();
                Ok(vec![
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: item.clone(),
                    },
                    ProviderEvent::AssistantContinuation {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: item.clone(),
                        continuation: AssistantContinuation::new("opaque".to_owned()),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: item.clone(),
                    },
                    ProviderEvent::ToolCallStarted {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: call.clone(),
                        name: "workspace.read".to_owned(),
                    },
                    ProviderEvent::ToolCallFinalized {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: call.clone(),
                        arguments: r#"{"path":"log.txt"}"#.to_owned(),
                    },
                    ProviderEvent::AssistantProposalAccepted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_ids: vec![item],
                        tool_call_ids: vec![call],
                    },
                    ProviderEvent::TransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id,
                        terminal: ProviderTerminal::completed(),
                    },
                ])
            }

            fn cancel(
                &mut self,
                _: &ModelAttemptId,
            ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
                unreachable!()
            }
        }

        ReadsThenAnswer(count)
    }

    fn first_turn_with_reads(count: usize) -> TestJournal {
        let mut journal = TestJournal {
            projection: SessionState::new(SessionId::new("read-session").unwrap()),
            ledger: Vec::new(),
        };
        let terminal = RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut reads_then_answer(count),
                &mut BatchTestPlanner,
                &mut AllowBatchTools,
                &mut BatchApprovalScript::default(),
                &mut BatchRecordingExecutor::default(),
                &mut BatchTestIds::default(),
                TurnId::new("read-turn").unwrap(),
                "check the log",
            )
            .unwrap();
        assert_eq!(terminal, TurnTerminalState::Committed);
        journal
    }

    #[test]
    fn early_guidance_stays_with_the_retained_batch_on_the_next_turn() {
        let correction = "exclude pending refunds";
        let mut journal = TestJournal {
            projection: SessionState::new(SessionId::new("read-session").unwrap()),
            ledger: Vec::new(),
        };
        let mut driver = RuntimeDriver::default();
        let mut ids = BatchTestIds::default();
        let turn_id = TurnId::new("read-turn").unwrap();
        let mut step = driver
            .start_turn_step(&mut journal, &mut ids, turn_id.clone(), "check the log")
            .unwrap();
        driver
            .admit_turn_guidance(
                &journal,
                CommandId::new("steer").unwrap(),
                turn_id,
                correction.to_owned(),
            )
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = step
        else {
            panic!("the initial request should dispatch");
        };
        step = driver
            .complete_provider_dispatch(
                &mut journal,
                &mut BatchTestPlanner,
                &mut AllowBatchTools,
                &mut BatchApprovalScript::default(),
                &mut ids,
                attempt_id,
                TerminalBatchProvider.send(request),
            )
            .unwrap();
        let terminal = driver
            .drive_step_sync(
                &mut journal,
                &mut reads_then_answer(3),
                &mut BatchTestPlanner,
                &mut AllowBatchTools,
                &mut BatchApprovalScript::default(),
                &mut BatchRecordingExecutor::default(),
                &mut ids,
                step,
            )
            .unwrap()
            .into_terminal()
            .unwrap();
        assert_eq!(terminal, TurnTerminalState::Committed);

        let (prepared, request) = driver
            .prepare_context_compaction(&journal, &mut ids, None)
            .unwrap();
        let cut = prepared.covered_ledger_entries as usize;
        assert!(matches!(
            journal.ledger[cut],
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                continuation: Some(_),
                ..
            }
        ));
        let next = TurnId::new("next-read-turn").unwrap();
        let input = UserInput::from("verify totals");
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                TerminalBatchProvider.send(request),
                Some((&next, &input)),
                None,
            )
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            request: ProviderRequest::Start { context, .. },
            ..
        } = driver
            .start_turn_step(&mut journal, &mut ids, next, input)
            .unwrap()
        else {
            panic!("the follow-up should dispatch");
        };
        let mut fork = journal.ledger.clone();
        let (user, inherited) = fork.split_last_mut().unwrap();
        let parent_end = inherited.len();
        // A child may reuse its parent's Turn ID.
        let SemanticLedgerEntry::UserInputAccepted { turn_id, .. } = user else {
            panic!("the pending request should be the last ledger entry");
        };
        *turn_id = TurnId::new("read-turn").unwrap();
        for compiled in [
            context,
            ContextCompiler::default()
                .compile_in_session(journal.projection.context_epoch(), &fork, &[parent_end])
                .unwrap(),
            ContextCompiler::default()
                .compile(journal.projection.context_epoch(), &journal.ledger)
                .unwrap(),
        ] {
            let retained: Vec<_> = compiled
                .fragments()
                .iter()
                .filter_map(|fragment| match fragment.content() {
                    ContextFragmentContent::Text(text) if text == correction => Some("correction"),
                    ContextFragmentContent::ToolCall { .. } => Some("call"),
                    ContextFragmentContent::ToolOutcome { .. } => Some("outcome"),
                    ContextFragmentContent::Text(text) if text == "verify totals" => {
                        Some("follow-up")
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(retained, ["correction", "call", "outcome", "follow-up"]);
        }
    }

    #[test]
    fn first_turn_compaction_keeps_the_last_native_batch_and_text_answer() {
        let mut driver = RuntimeDriver::default();
        let mut ids = TestIds;
        let mut journal = first_turn_with_reads(2);
        let (prepared, request) = driver
            .prepare_context_compaction(&journal, &mut ids, None)
            .unwrap();
        let cut = prepared.covered_ledger_entries as usize;
        assert!(matches!(
            &journal.ledger[cut..],
            [
                SemanticLedgerEntry::FinalAssistantItemCommitted { continuation: Some(_), .. },
                SemanticLedgerEntry::CanonicalToolIntentRecorded { .. },
                SemanticLedgerEntry::ApprovalResolved { .. },
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. },
                SemanticLedgerEntry::FinalAssistantItemCommitted { text, .. }
            ] if text == "done"
        ));
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                TerminalBatchProvider.send(request),
                None,
                None,
            )
            .unwrap();
        assert!(matches!(
            driver.prepare_context_compaction(&journal, &mut ids, None),
            Err(RuntimeDriverError::ContextCompactionUnavailable)
        ));
    }

    fn image_driver() -> RuntimeDriver {
        #[derive(Debug)]
        struct Reader;
        impl crate::ContextAttachmentReader for Reader {
            fn read(&self, reference: &crate::CasBlobReferenceV1) -> Result<Vec<u8>, String> {
                Ok(vec![0; reference.size_bytes() as usize])
            }
        }
        RuntimeDriver::with_context_compiler(
            ContextCompiler::default().with_attachment_reader(std::sync::Arc::new(Reader)),
        )
    }

    fn image_attachment(mib: u8) -> crate::InputAttachment {
        crate::InputAttachment::new(
            crate::InputAttachmentPath::new(format!("image-{mib}.png")).unwrap(),
            crate::CasBlobReferenceV1::new(
                crate::Sha256Digest::from_bytes([mib; 32]),
                u64::from(mib) * 1024 * 1024,
                "image/png",
                crate::CasSensitivity::Workspace,
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn compaction_checks_reprojected_user_and_last_tool_images_before_dispatch() {
        use crate::{MAX_CONTEXT_IMAGE_BYTES, MAX_INPUT_IMAGE_BYTES};
        use codepursuit_protocol::{CanonicalToolOutcome, ToolImageReference};

        let mut journal = first_turn_with_reads(2);
        let SemanticLedgerEntry::UserInputAccepted { attachments, .. } = &mut journal.ledger[0]
        else {
            unreachable!()
        };
        attachments.push(image_attachment(4));
        let image = ToolImageReference {
            digest: "b".repeat(64),
            size_bytes: MAX_INPUT_IMAGE_BYTES as u64,
            media_type: "image/png".to_owned(),
        };
        let last = journal
            .ledger
            .iter_mut()
            .rev()
            .find_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    outcome: CanonicalToolOutcome::Effect(effect),
                    ..
                } => effect.result.as_mut(),
                _ => None,
            })
            .unwrap();
        *last = last.clone().with_image_references(vec![image; 2]).unwrap();
        let mut driver = image_driver();
        assert!(matches!(
            driver.prepare_context_compaction(&journal, &mut TestIds, None),
            Err(RuntimeDriverError::Context(ContextError::ImageBudgetExceeded {
                required,
                available: MAX_CONTEXT_IMAGE_BYTES
            })) if required == 3 * MAX_INPUT_IMAGE_BYTES
        ));
        // A new Turn replaces the covered user request. The last two
        // tool images fit exactly when the new input is text only.
        driver
            .prepare_context_compaction_with_input(
                &journal,
                &mut TestIds,
                None,
                Some(&UserInput::from("continue")),
            )
            .unwrap();
    }

    #[test]
    fn compaction_falls_back_when_summary_reprojects_too_many_images() {
        use codepursuit_protocol::ToolImageReference;

        struct ImageReads(std::vec::IntoIter<crate::InputAttachment>);
        impl EffectExecutor for ImageReads {
            fn execute(
                &mut self,
                dispatch: EffectDispatch,
            ) -> Result<ToolHandlerReturn, RuntimePortError> {
                let image = self.0.next().expect("each image is read once");
                let blob = image.blob();
                let mut result = result_for_dispatch(&dispatch, "image");
                result.result = result
                    .result
                    .with_image_references(vec![ToolImageReference {
                        digest: blob.digest().to_lower_hex(),
                        size_bytes: blob.size_bytes(),
                        media_type: blob.media_type().to_owned(),
                    }])
                    .unwrap();
                Ok(result)
            }

            fn cancel(
                &mut self,
                _: EffectCancellationRequest,
            ) -> Result<EffectOutcome, RuntimePortError> {
                unreachable!()
            }
        }

        const MIB: usize = 1024 * 1024;
        let exceeded = |mib| {
            RuntimeDriverError::Context(ContextError::ImageBudgetExceeded {
                required: mib * MIB,
                available: crate::MAX_CONTEXT_IMAGE_BYTES,
            })
        };
        let mut driver = image_driver();
        let mut ids = BatchTestIds::default();
        let mut journal = TestJournal {
            projection: SessionState::new(SessionId::new("image-session").unwrap()),
            ledger: Vec::new(),
        };
        let images = UserInput {
            text: "check three images".to_owned(),
            attachments: (1..=3).map(image_attachment).collect(),
        };
        let mut reads = ImageReads(images.attachments.clone().into_iter());
        let mut provider = reads_then_answer(3);
        let mut approval = BatchApprovalScript::default();

        // Original images occupy 6 MiB. After two reads, compact the first
        // read and keep the second (2 MiB) with the original request.
        let first = driver.run_turn(
            &mut journal,
            &mut provider,
            &mut BatchTestPlanner,
            &mut AllowBatchTools,
            &mut approval,
            &mut reads,
            &mut ids,
            TurnId::new("images").unwrap(),
            images,
        );
        assert_eq!(first.unwrap_err(), exceeded(9));
        let (prepared, request) = driver
            .prepare_context_compaction(&journal, &mut ids, None)
            .unwrap();
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                TerminalBatchProvider.send(request),
                None,
                None,
            )
            .unwrap();
        let before_last_read = journal.ledger.len();

        // The third read alone (3 MiB) no longer fits with the original input.
        let next = driver.recover_turn(
            &mut journal,
            &mut provider,
            &mut BatchTestPlanner,
            &mut AllowBatchTools,
            &mut approval,
            &mut reads,
            &mut ids,
        );
        assert_eq!(next.unwrap_err(), exceeded(11));
        assert_eq!(
            driver
                .prepare_context_compaction(&journal, &mut ids, None)
                .unwrap_err(),
            exceeded(9),
        );
        driver.fail_active_turn(&mut journal, &mut ids).unwrap();

        // A fresh text Turn drops the covered images, keeping both recent reads.
        let text = driver
            .run_turn(
                &mut journal,
                &mut TerminalBatchProvider,
                &mut BatchTestPlanner,
                &mut AllowBatchTools,
                &mut approval,
                &mut reads,
                &mut ids,
                TurnId::new("text").unwrap(),
                "continue",
            )
            .unwrap();
        assert_eq!(text, TurnTerminalState::Committed);
        let id = TurnId::new("new-image").unwrap();
        let pending = UserInput {
            text: "compare".to_owned(),
            attachments: vec![image_attachment(4)],
        };
        assert_eq!(
            driver
                .start_turn_step(&mut journal, &mut ids, id.clone(), pending.clone())
                .unwrap_err(),
            exceeded(9),
        );

        // The longest summary prefix reprojects 6 + 2 + 3 MiB. The previous
        // complete boundary fits 6 + 2 and leaves 3 + 4 for the next Turn.
        let (prepared, request) = driver
            .prepare_context_compaction_with_input(&journal, &mut ids, None, Some(&pending))
            .unwrap();
        assert_eq!(prepared.covered_ledger_entries as usize, before_last_read);
        assert!(
            matches!(&request, ProviderRequest::Start { context, .. } if context.image_bytes() == 8 * MIB)
        );
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                TerminalBatchProvider.send(request),
                Some((&id, &pending)),
                None,
            )
            .unwrap();
        let step = driver
            .start_turn_step(&mut journal, &mut ids, id, pending)
            .unwrap();
        assert!(matches!(step, RuntimeStep::ProviderDispatch {
            request: ProviderRequest::Start { context, .. }, ..
        } if context.image_bytes() == 7 * MIB));
    }

    #[test]
    fn first_turn_compaction_never_summarizes_only_the_request() {
        let journal = first_turn_with_reads(1);
        assert!(matches!(
            RuntimeDriver::default().prepare_context_compaction(&journal, &mut TestIds, None),
            Err(RuntimeDriverError::ContextCompactionUnavailable)
        ));
        let journal = first_turn_with_reads(2);
        let limit = CONTEXT_COMPACTION_PROMPT.len() + "check the log".len();
        let compiler = ContextCompiler::new(Vec::new(), crate::ContextBudget::new(limit).unwrap());
        assert!(matches!(
            RuntimeDriver::with_context_compiler(compiler).prepare_context_compaction(
                &journal,
                &mut TestIds,
                None
            ),
            Err(RuntimeDriverError::Context(
                ContextError::BudgetExceeded { .. }
            ))
        ));
    }

    #[test]
    fn first_turn_compaction_can_move_back_by_a_complete_batch() {
        let journal = first_turn_with_reads(3);
        let first_end = journal
            .ledger
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
                )
            })
            .unwrap()
            + 1;
        let limit = ContextCompiler::default()
            .compile_for_compaction(
                ContextEpoch(0),
                &journal.ledger[..first_end],
                CONTEXT_COMPACTION_PROMPT.to_owned(),
                &[],
            )
            .unwrap()
            .total_bytes();
        let compiler = ContextCompiler::new(Vec::new(), crate::ContextBudget::new(limit).unwrap());
        let (prepared, _) = RuntimeDriver::with_context_compiler(compiler)
            .prepare_context_compaction(&journal, &mut TestIds, None)
            .unwrap();
        assert_eq!(prepared.covered_ledger_entries as usize, first_end);
    }

    #[test]
    fn compaction_uses_largest_fitting_stable_attempt_prefix() {
        let first_turn = TurnId::new("prefix-first-turn").unwrap();
        let first_attempt = ModelAttemptId::new("prefix-first-attempt").unwrap();
        let call_id = ToolCallId::new("prefix-tool-call").unwrap();
        let effect_id = EffectId::new("prefix-effect").unwrap();
        let intent = ToolIntent::new(
            call_id.clone(),
            crate::ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                "prefix-test",
                codepursuit_protocol::WorkspaceId::new("prefix-workspace").unwrap(),
            )
            .unwrap(),
            "workspace.read",
            "{}",
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(
                effect_id.clone(),
                EffectRecovery::SafeRetry,
            )],
        )
        .unwrap();
        let second_turn = TurnId::new("prefix-second-turn").unwrap();
        let second_attempt = ModelAttemptId::new("prefix-second-attempt").unwrap();
        let current_turn = TurnId::new("prefix-current-turn").unwrap();
        let current_attempt = ModelAttemptId::new("prefix-current-attempt").unwrap();
        let ledger = vec![
            SemanticLedgerEntry::UserInputAccepted {
                turn_id: first_turn.clone(),
                source: TurnInputSource::User,
                input: "first request".to_owned(),
                attachments: Vec::new(),
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: first_turn.clone(),
                attempt_id: first_attempt.clone(),
                assistant_item_id: AssistantItemId::new("prefix-first-assistant").unwrap(),
                text: "first answer before a complete tool batch".to_owned(),
                continuation: None,
            },
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: first_turn.clone(),
                attempt_id: first_attempt.clone(),
                tool_call_id: call_id.clone(),
                proposal: ToolProposal::new(call_id.clone(), "workspace.read", "{}").unwrap(),
                intent: intent.clone(),
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id: first_turn,
                attempt_id: first_attempt,
                tool_call_id: call_id,
                intent_digest: intent.digest().clone(),
                outcome: codepursuit_protocol::CanonicalToolOutcome::Effect(
                    codepursuit_protocol::EffectToolOutcome {
                        effect_id,
                        outcome: EffectOutcome::Applied,
                        result: None,
                    },
                ),
            },
            SemanticLedgerEntry::UserInputAccepted {
                turn_id: second_turn.clone(),
                source: TurnInputSource::User,
                input: "second request retained in the selected prefix".to_owned(),
                attachments: Vec::new(),
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: second_turn,
                attempt_id: second_attempt,
                assistant_item_id: AssistantItemId::new("prefix-second-assistant").unwrap(),
                text: "second answer remains in the raw suffix".to_owned(),
                continuation: None,
            },
            SemanticLedgerEntry::UserInputAccepted {
                turn_id: current_turn.clone(),
                source: TurnInputSource::User,
                input: "current request remains in the raw suffix".to_owned(),
                attachments: Vec::new(),
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: current_turn.clone(),
                attempt_id: current_attempt.clone(),
                assistant_item_id: AssistantItemId::new("prefix-current-assistant").unwrap(),
                text: "current answer remains in the raw suffix".to_owned(),
                continuation: None,
            },
        ];

        let mut projection = SessionState::new(SessionId::new("prefix-session").unwrap());
        projection = apply_test_action(
            projection,
            ReducerAction::StartTurn {
                turn_id: current_turn.clone(),
            },
        );
        projection = apply_test_action(
            projection,
            ReducerAction::StartModelAttempt {
                attempt_id: current_attempt.clone(),
            },
        );
        projection = apply_test_action(
            projection,
            ReducerAction::RecordProviderBatch {
                continuation_offer: None,
                attempt_id: current_attempt.clone(),
                observation: None,
                assistant_items: vec![
                    CommittedAssistantItem::new(
                        AssistantItemId::new("prefix-current-assistant").unwrap(),
                        "current answer remains in the raw suffix",
                    )
                    .unwrap(),
                ],
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
            },
        );
        projection = apply_test_action(projection, ReducerAction::BeginTurnCommit);
        projection = apply_test_action(projection, ReducerAction::CommitTurn);

        let prompt = CONTEXT_COMPACTION_PROMPT.to_owned();
        let prefix_bytes = ContextCompiler::default()
            .compile_for_compaction(ContextEpoch(0), &ledger[..5], prompt.clone(), &[])
            .unwrap()
            .total_bytes();
        let constrained =
            ContextCompiler::new(Vec::new(), crate::ContextBudget::new(prefix_bytes).unwrap());
        assert!(matches!(
            constrained.compile_for_compaction(ContextEpoch(0), &ledger[..7], prompt.clone(), &[]),
            Err(ContextError::BudgetExceeded { .. })
        ));

        let mut journal = TestJournal { projection, ledger };
        let mut ids = TestIds;
        let smallest_candidate_bytes = ContextCompiler::default()
            .compile_for_compaction(ContextEpoch(0), &journal.ledger[..1], prompt.clone(), &[])
            .unwrap()
            .total_bytes();
        let no_fit_compiler = ContextCompiler::new(
            Vec::new(),
            crate::ContextBudget::new(smallest_candidate_bytes - 1).unwrap(),
        );
        let before_no_fit_projection = journal.projection.clone();
        let before_no_fit_ledger = journal.ledger.clone();
        assert!(matches!(
            RuntimeDriver::with_context_compiler(no_fit_compiler)
                .prepare_context_compaction(&journal, &mut ids, None),
            Err(RuntimeDriverError::Context(
                ContextError::BudgetExceeded { .. }
            ))
        ));
        assert_eq!(journal.projection, before_no_fit_projection);
        assert_eq!(journal.ledger, before_no_fit_ledger);

        let driver = &mut RuntimeDriver::with_context_compiler(constrained);
        let (prepared, request) = driver
            .prepare_context_compaction(&journal, &mut ids, None)
            .unwrap();
        assert_eq!(prepared.covered_ledger_entries, 5);
        let ProviderRequest::Start { context, .. } = request else {
            panic!("context compaction starts a Provider request");
        };
        for index in [2, 3, 4] {
            assert!(context.fragments().iter().any(|fragment| {
                fragment.source() == &crate::ContextFragmentSource::LedgerEntry(index)
            }));
        }
        assert!(!context.fragments().iter().any(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::Text(text)
                    | ContextFragmentContent::UserInput { text, .. }
                    | ContextFragmentContent::AssistantMessage { text, .. }
                    if text.contains("second answer remains in the raw suffix")
            )
        }));

        let before_ledger = journal.ledger.clone();
        let summary_attempt = prepared.attempt_id.clone();
        let summary_item = AssistantItemId::new("prefix-summary-assistant").unwrap();
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                Ok(vec![
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: summary_attempt.clone(),
                        assistant_item_id: summary_item.clone(),
                    },
                    ProviderEvent::AssistantTextDelta {
                        attempt_id: summary_attempt.clone(),
                        assistant_item_id: summary_item.clone(),
                        fragment: "stable prefix summary".to_owned(),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: summary_attempt.clone(),
                        assistant_item_id: summary_item.clone(),
                    },
                    ProviderEvent::AssistantProposalAccepted {
                        attempt_id: summary_attempt.clone(),
                        assistant_item_ids: vec![summary_item],
                        tool_call_ids: Vec::new(),
                    },
                    ProviderEvent::TransportEnded {
                        attempt_id: summary_attempt.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id: summary_attempt,
                        terminal: ProviderTerminal::completed(),
                    },
                ]),
                None,
                None,
            )
            .unwrap();

        assert_eq!(&journal.ledger[..before_ledger.len()], &before_ledger);
        let SemanticLedgerEntry::ContextSummaryCommitted { summary } =
            journal.ledger.last().unwrap()
        else {
            panic!("compaction should append a summary");
        };
        assert_eq!(summary.covered_ledger_entries(), 5);
        // Coverage can still advance to the current request, but that prefix
        // would omit the summary we just committed.
        assert!(matches!(
            RuntimeDriver::default().prepare_context_compaction(&journal, &mut ids, None),
            Err(RuntimeDriverError::ContextCompactionUnavailable)
        ));
        let context = ContextCompiler::default()
            .compile(journal.projection.context_epoch(), &journal.ledger)
            .unwrap();
        for expected in [
            "second answer remains in the raw suffix",
            "current request remains in the raw suffix",
            "current answer remains in the raw suffix",
        ] {
            assert!(context.fragments().iter().any(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::Text(text)
                        | ContextFragmentContent::UserInput { text, .. }
                        | ContextFragmentContent::AssistantMessage { text, .. }
                        if text == expected
                )
            }));
        }
    }

    #[test]
    fn accepted_compaction_retains_diagnostics_with_usage_and_elapsed_metrics() {
        let turn_id = codepursuit_protocol::TurnId::new("summary-turn").unwrap();
        let attempt_id = ModelAttemptId::new("accepted-attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("accepted-assistant").unwrap();
        let usage = ProviderUsage::new(
            crate::UsageSource::ProviderReported,
            crate::UsageFinality::Final,
            Some(12),
            Some(4),
            None,
            None,
            Some(16),
        )
        .unwrap();
        let diagnostic = ProviderDiagnostic::new(
            "anthropic.input_transformations.prefix_binding_mismatch",
            crate::ProviderDiagnosticDisposition::IgnoredOptional,
        )
        .unwrap();
        let assistant = CommittedAssistantItem::new(assistant_item_id.clone(), "accepted").unwrap();

        let mut state =
            SessionState::new(codepursuit_protocol::SessionId::new("summary-session").unwrap());
        state = apply_test_action(
            state,
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        );
        state = apply_test_action(
            state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        state = apply_test_action(
            state,
            ReducerAction::RecordProviderBatch {
                continuation_offer: None,
                attempt_id: attempt_id.clone(),
                observation: None,
                assistant_items: vec![assistant],
                proposals: Vec::new(),
                usage: vec![usage.clone()],
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
            },
        );
        state = apply_test_action(state, ReducerAction::BeginTurnCommit);
        state = apply_test_action(state, ReducerAction::CommitTurn);

        let ledger = vec![
            SemanticLedgerEntry::UserInputAccepted {
                turn_id: codepursuit_protocol::TurnId::new("prior-turn").unwrap(),
                source: TurnInputSource::User,
                input: "prior work".to_owned(),
                attachments: Vec::new(),
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: codepursuit_protocol::TurnId::new("prior-turn").unwrap(),
                attempt_id: ModelAttemptId::new("prior-attempt").unwrap(),
                assistant_item_id: AssistantItemId::new("prior-assistant").unwrap(),
                text: "prior answer".to_owned(),
                continuation: None,
            },
            SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn_id.clone(),
                source: TurnInputSource::User,
                input: "continue".to_owned(),
                attachments: Vec::new(),
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text: "accepted".to_owned(),
                continuation: None,
            },
        ];
        let mut journal = TestJournal {
            projection: state,
            ledger,
        };
        let mut ids = TestIds;
        let driver = &mut RuntimeDriver::default();
        let (prepared, _) = driver
            .prepare_context_compaction(&journal, &mut ids, None)
            .unwrap();
        let summary_attempt = prepared.attempt_id.clone();
        let summary_item_id = AssistantItemId::new("summary-assistant").unwrap();
        let completion = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: summary_attempt.clone(),
                assistant_item_id: summary_item_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: summary_attempt.clone(),
                assistant_item_id: summary_item_id.clone(),
                fragment: "compressed".to_owned(),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: summary_attempt.clone(),
                assistant_item_id: summary_item_id.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: summary_attempt.clone(),
                assistant_item_ids: vec![summary_item_id.clone()],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::UsageObserved {
                attempt_id: summary_attempt.clone(),
                usage: usage.clone(),
            },
            ProviderEvent::DiagnosticObserved {
                attempt_id: summary_attempt.clone(),
                diagnostic: diagnostic.clone(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: summary_attempt.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: summary_attempt.clone(),
                terminal: ProviderTerminal::completed().with_models(request_models()),
            },
        ];

        let before_projection = journal.projection.clone();
        let before_ledger = journal.ledger.clone();
        let empty_completion = completion
            .iter()
            .filter(|event| !matches!(event, ProviderEvent::AssistantTextDelta { .. }))
            .cloned()
            .collect();
        assert!(matches!(
            driver.complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared.clone(),
                Ok(empty_completion),
                None,
                Some(37),
            ),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "context compaction returned no non-empty Assistant text"
            ))
        ));
        assert_eq!(
            journal.projection.revision().0,
            before_projection.revision().0 + 1
        );
        assert_eq!(
            journal.projection.context_epoch(),
            before_projection.context_epoch()
        );
        assert_eq!(
            journal.projection.current_turn(),
            before_projection.current_turn()
        );
        assert_eq!(journal.ledger, before_ledger);

        let tool_call_id = ToolCallId::new("summary-tool-call").unwrap();
        let mut tool_completion = completion.clone();
        let proposal_index = tool_completion
            .iter()
            .position(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
            .unwrap();
        if let ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. } =
            &mut tool_completion[proposal_index]
        {
            *tool_call_ids = vec![tool_call_id.clone()];
        } else {
            unreachable!();
        }
        tool_completion.splice(
            proposal_index..proposal_index,
            [
                ProviderEvent::ToolCallStarted {
                    attempt_id: summary_attempt.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "process.run".to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: summary_attempt.clone(),
                    tool_call_id,
                    arguments: "{}".to_owned(),
                },
            ],
        );
        assert!(matches!(
            driver.complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared.clone(),
                Ok(tool_completion),
                None,
                Some(37),
            ),
            Err(RuntimeDriverError::InvalidProviderSequence(
                "context compaction proposed Tool calls"
            ))
        ));
        assert_eq!(
            journal.projection.revision().0,
            before_projection.revision().0 + 2
        );
        assert_eq!(
            journal.projection.context_epoch(),
            before_projection.context_epoch()
        );
        assert_eq!(
            journal.projection.current_turn(),
            before_projection.current_turn()
        );
        assert_eq!(journal.ledger, before_ledger);

        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                Ok(completion),
                None,
                Some(37),
            )
            .unwrap();

        let SemanticLedgerEntry::ContextSummaryCommitted { summary } =
            journal.ledger.last().unwrap()
        else {
            panic!("compaction should append a summary");
        };
        assert_eq!(
            summary.request_models(),
            Some((&summary_attempt, &request_models()))
        );
        assert_eq!(summary.usage(), std::slice::from_ref(&usage));
        assert_eq!(summary.elapsed_millis(), Some(37));
        assert_eq!(summary.diagnostics(), std::slice::from_ref(&diagnostic));
    }

    #[test]
    fn admitted_guidance_promotes_once_before_same_turn_continuation() {
        struct TrackingJournal {
            inner: TestJournal,
            acceptance: Option<(CommandId, Option<InputConsumption>)>,
        }
        impl RuntimeJournal for TrackingJournal {
            fn projection(&self) -> &SessionState {
                &self.inner.projection
            }
            fn ledger(&self) -> &[SemanticLedgerEntry] {
                &self.inner.ledger
            }
            fn commit(
                &mut self,
                command_id: CommandId,
                expected_revision: codepursuit_protocol::Revision,
                reduction: Reduction,
                ledger_delta: Vec<SemanticLedgerEntry>,
            ) -> Result<JournalCommit, RuntimePortError> {
                self.inner
                    .commit(command_id, expected_revision, reduction, ledger_delta)
            }
            fn commit_start_turn(
                &mut self,
                command_id: CommandId,
                expected_revision: codepursuit_protocol::Revision,
                reduction: Reduction,
                ledger_delta: Vec<SemanticLedgerEntry>,
                consumption: Option<&InputConsumption>,
            ) -> Result<JournalCommit, RuntimePortError> {
                self.acceptance = Some((command_id.clone(), consumption.cloned()));
                self.commit(command_id, expected_revision, reduction, ledger_delta)
            }
        }
        let session_id = codepursuit_protocol::SessionId::new("guidance-runtime-session").unwrap();
        let turn_id = codepursuit_protocol::TurnId::new("guidance-runtime-turn").unwrap();
        let attempt_id = ModelAttemptId::new("guidance-runtime-attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("guidance-runtime-assistant").unwrap();
        let mut state = SessionState::new(session_id);
        state = apply_test_action(
            state,
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        );
        state = apply_test_action(
            state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        state = apply_test_action(
            state,
            ReducerAction::RecordProviderBatch {
                continuation_offer: None,
                attempt_id: attempt_id.clone(),
                observation: None,
                assistant_items: vec![
                    CommittedAssistantItem::new(assistant_item_id.clone(), "answer").unwrap(),
                ],
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
            },
        );
        let mut journal = TrackingJournal {
            inner: TestJournal {
                projection: state,
                ledger: vec![
                    SemanticLedgerEntry::UserInputAccepted {
                        turn_id: turn_id.clone(),
                        source: TurnInputSource::User,
                        input: "original request".to_owned(),
                        attachments: Vec::new(),
                    },
                    SemanticLedgerEntry::FinalAssistantItemCommitted {
                        turn_id: turn_id.clone(),
                        attempt_id,
                        assistant_item_id,
                        text: "answer".to_owned(),
                        continuation: None,
                    },
                ],
            },
            acceptance: None,
        };
        let mut ids = TestIds;
        let mut driver = RuntimeDriver::default();
        let guidance_command_id =
            codepursuit_protocol::CommandId::new("guidance-runtime-command").unwrap();
        driver
            .admit_turn_guidance_with_consumption(
                &journal,
                guidance_command_id.clone(),
                turn_id.clone(),
                "continue with the edge case".to_owned(),
                Some(InputConsumption::Recovery {
                    recovery_id: "recovery-guidance".to_owned(),
                    version: 4,
                }),
            )
            .unwrap();
        assert_eq!(
            driver
                .pending_turn_guidance()
                .expect("guidance remains pending before promotion")
                .command_id(),
            &guidance_command_id
        );
        let revision = journal.projection().revision();
        let step = driver
            .promote_pending_turn_guidance(&mut journal, &mut ids)
            .unwrap()
            .expect("pending guidance starts a continuation");
        assert!(!driver.has_pending_turn_guidance());
        assert_eq!(journal.projection().revision().0, revision.0 + 1);
        assert_eq!(
            journal.acceptance,
            Some((
                guidance_command_id,
                Some(InputConsumption::Recovery {
                    recovery_id: "recovery-guidance".to_owned(),
                    version: 4
                })
            ))
        );
        assert!(matches!(
            step,
            RuntimeStep::ProviderDispatch {
                request: ProviderRequest::Continue { .. },
                ..
            }
        ));
        assert!(matches!(
            journal.ledger().last(),
            Some(SemanticLedgerEntry::UserInputAccepted { turn_id: id, input, .. })
                if id == &turn_id && input == "continue with the edge case"
        ));
        assert_eq!(
            journal
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .len(),
            2
        );
    }

    #[test]
    fn context_summary_request_excludes_admitted_but_unpromoted_guidance() {
        let session_id = codepursuit_protocol::SessionId::new("summary-guidance-session").unwrap();
        let turn_id = codepursuit_protocol::TurnId::new("summary-guidance-turn").unwrap();
        let attempt_id = ModelAttemptId::new("summary-guidance-attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("summary-guidance-assistant").unwrap();
        let mut state = SessionState::new(session_id);
        state = apply_test_action(
            state,
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        );
        state = apply_test_action(
            state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        state = apply_test_action(
            state,
            ReducerAction::RecordProviderBatch {
                continuation_offer: None,
                attempt_id: attempt_id.clone(),
                observation: None,
                assistant_items: vec![
                    CommittedAssistantItem::new(assistant_item_id.clone(), "answer").unwrap(),
                ],
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
            },
        );
        let mut journal = TestJournal {
            projection: state,
            ledger: vec![
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: TurnId::new("summary-guidance-prior").unwrap(),
                    source: TurnInputSource::User,
                    input: "prior request".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: TurnId::new("summary-guidance-prior").unwrap(),
                    attempt_id: ModelAttemptId::new("summary-guidance-prior-attempt").unwrap(),
                    assistant_item_id: AssistantItemId::new("summary-guidance-prior-assistant")
                        .unwrap(),
                    text: "prior answer".to_owned(),
                    continuation: None,
                },
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn_id.clone(),
                    source: TurnInputSource::User,
                    input: "original request".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: turn_id.clone(),
                    attempt_id,
                    assistant_item_id,
                    text: "answer".to_owned(),
                    continuation: None,
                },
            ],
        };
        let mut ids = TestIds;
        let mut driver = RuntimeDriver::default();
        driver
            .admit_turn_guidance(
                &journal,
                codepursuit_protocol::CommandId::new("summary-guidance-command").unwrap(),
                turn_id,
                "pending guidance must stay local".to_owned(),
            )
            .unwrap();
        journal.projection =
            apply_test_action(journal.projection.clone(), ReducerAction::BeginTurnCommit);
        journal.projection =
            apply_test_action(journal.projection.clone(), ReducerAction::CommitTurn);

        let (prepared, request) = driver
            .prepare_context_compaction(&journal, &mut ids, None)
            .unwrap();
        let ProviderRequest::Start { context, .. } = request else {
            panic!("context compaction starts a Provider request");
        };
        let request_contains_pending = context.fragments().iter().any(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::Text(text) | ContextFragmentContent::UserInput { text, .. }
                    if text.contains("pending guidance must stay local")
            )
        });
        assert!(!request_contains_pending);

        let summary_attempt_id = prepared.attempt_id.clone();
        let summary_item_id = AssistantItemId::new("summary-guidance-summary").unwrap();
        let summary_text = if request_contains_pending {
            "pending guidance must stay local"
        } else {
            "durable summary"
        };
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                Ok(vec![
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: summary_attempt_id.clone(),
                        assistant_item_id: summary_item_id.clone(),
                    },
                    ProviderEvent::AssistantTextDelta {
                        attempt_id: summary_attempt_id.clone(),
                        assistant_item_id: summary_item_id.clone(),
                        fragment: summary_text.to_owned(),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: summary_attempt_id.clone(),
                        assistant_item_id: summary_item_id.clone(),
                    },
                    ProviderEvent::AssistantProposalAccepted {
                        attempt_id: summary_attempt_id.clone(),
                        assistant_item_ids: vec![summary_item_id],
                        tool_call_ids: Vec::new(),
                    },
                    ProviderEvent::TransportEnded {
                        attempt_id: summary_attempt_id.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id: summary_attempt_id,
                        terminal: ProviderTerminal::completed(),
                    },
                ]),
                None,
                None,
            )
            .unwrap();
        let SemanticLedgerEntry::ContextSummaryCommitted { summary } =
            journal.ledger.last().unwrap()
        else {
            panic!("summary commit should be durable");
        };
        assert_eq!(summary.text(), "durable summary");
    }

    #[derive(Default)]
    struct BatchTestPlanner;

    impl ToolPlanner for BatchTestPlanner {
        fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
            if call.name() == "reject" {
                return Err(RuntimePortError::with_kind(
                    RuntimePortErrorKind::ToolPlanningRejected,
                    "rejected test proposal",
                ));
            }
            let operation = match call.name() {
                "read" | "workspace.read" => "workspace.read",
                "web.fetch" => "web.fetch",
                "write" => "workspace.write",
                _ => "custom.unknown",
            };
            let (resources, egress, recovery) = match call.name() {
                "workspace.read" => (
                    vec!["workspace:batch-test-workspace:nested/file.txt:read".to_owned()],
                    Vec::new(),
                    EffectRecovery::SafeRetry,
                ),
                "web.fetch" => (
                    vec!["https://example.test/docs".to_owned()],
                    vec!["https://example.test".to_owned()],
                    EffectRecovery::ManualRecovery,
                ),
                _ => (
                    Vec::new(),
                    vec!["https://example.test".to_owned()],
                    EffectRecovery::ManualRecovery,
                ),
            };
            ToolIntent::new(
                call.tool_call_id().clone(),
                crate::ToolPrincipal::new(
                    ToolPrincipalKind::Builtin,
                    "batch-test-planner",
                    codepursuit_protocol::WorkspaceId::new("batch-test-workspace").unwrap(),
                )
                .unwrap(),
                operation,
                call.arguments(),
                resources,
                egress,
                vec![PlannedEffect::new(
                    EffectId::new(format!("effect-{}", call.tool_call_id().as_str())).unwrap(),
                    recovery,
                )],
            )
            .map_err(|error| RuntimePortError::new(error.to_string()))
        }

        fn is_independent_read(&self, intent: &ToolIntent) -> bool {
            matches!(
                intent.normalized_operation(),
                "workspace.read" | "web.fetch"
            )
        }
    }

    struct AllowBatchTools;

    impl ToolAuthorizer for AllowBatchTools {
        fn authorize(
            &mut self,
            _intent: &ToolIntent,
        ) -> Result<AuthorizationDecision, RuntimePortError> {
            Ok(AuthorizationDecision::Allowed)
        }
    }

    #[derive(Default)]
    struct BatchApprovalScript {
        pending_call: Option<String>,
        denied_call: Option<String>,
    }

    #[derive(Default)]
    struct BatchTestIds {
        command: u64,
        attempt: u64,
        approval: u64,
    }

    impl RuntimeIds for BatchTestIds {
        fn next_command_id(&mut self) -> Result<CommandId, RuntimePortError> {
            let id = CommandId::new(format!("batch-command-{}", self.command)).unwrap();
            self.command += 1;
            Ok(id)
        }

        fn next_attempt_id(&mut self) -> Result<ModelAttemptId, RuntimePortError> {
            let id = ModelAttemptId::new(format!("batch-attempt-{}", self.attempt)).unwrap();
            self.attempt += 1;
            Ok(id)
        }

        fn next_approval_id(&mut self) -> Result<ApprovalId, RuntimePortError> {
            let id = ApprovalId::new(format!("batch-approval-{}", self.approval)).unwrap();
            self.approval += 1;
            Ok(id)
        }
    }

    impl ApprovalPort for BatchApprovalScript {
        fn decide(
            &mut self,
            _approval_id: &ApprovalId,
            intent: &ToolIntent,
        ) -> Result<Option<ApprovalResolution>, RuntimePortError> {
            let call_id = intent.tool_call_id().as_str();
            if self.pending_call.as_deref() == Some(call_id) {
                return Ok(None);
            }
            Ok(Some(ApprovalResolution {
                decision: if self.denied_call.as_deref() == Some(call_id) {
                    ApprovalDecision::Deny
                } else {
                    ApprovalDecision::AllowOnce
                },
                rejection_note: None,
            }))
        }
    }

    fn complete_batch_test_response(
        names: &[&str],
        approval: BatchApprovalScript,
    ) -> (
        TestJournal,
        RuntimeDriver,
        BatchTestIds,
        BatchTestPlanner,
        AllowBatchTools,
        BatchApprovalScript,
        ModelAttemptId,
        RuntimeStep,
    ) {
        let mut journal = TestJournal {
            projection: SessionState::new(SessionId::new("batch-session").unwrap()),
            ledger: Vec::new(),
        };
        let mut driver = RuntimeDriver::default();
        let mut ids = BatchTestIds::default();
        let turn_id = TurnId::new("batch-turn").unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
            .start_turn_step(&mut journal, &mut ids, turn_id, "read these files")
            .unwrap()
        else {
            panic!("a new Turn starts a Provider request");
        };

        let tool_call_ids = names
            .iter()
            .enumerate()
            .map(|(index, _)| ToolCallId::new(format!("call-{index}")).unwrap())
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        for (name, tool_call_id) in names.iter().zip(&tool_call_ids) {
            events.push(ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: (*name).to_owned(),
            });
            events.push(ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: match *name {
                    "workspace.read" => r#"{"path":"nested/file.txt"}"#,
                    "web.fetch" => r#"{"url":"https://example.test/docs"}"#,
                    _ => "{}",
                }
                .to_owned(),
            });
        }
        events.extend([
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids,
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ]);

        let mut planner = BatchTestPlanner;
        let mut authorizer = AllowBatchTools;
        let mut approval = approval;
        let step = driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id.clone(),
                Ok(events),
            )
            .unwrap();
        (
            journal, driver, ids, planner, authorizer, approval, attempt_id, step,
        )
    }

    fn result_for_dispatch(dispatch: &EffectDispatch, label: &str) -> ToolHandlerReturn {
        ToolHandlerReturn::new(
            dispatch.request().effect().effect_id().clone(),
            EffectOutcome::Applied,
            ToolResult::text(
                label,
                codepursuit_protocol::ToolResultSensitivity::Public,
                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap(),
        )
    }

    #[derive(Default)]
    struct BatchRecordingExecutor {
        executed_calls: Vec<String>,
    }

    impl EffectExecutor for BatchRecordingExecutor {
        fn execute(
            &mut self,
            dispatch: EffectDispatch,
        ) -> Result<ToolHandlerReturn, RuntimePortError> {
            self.executed_calls.push(
                dispatch
                    .request()
                    .intent()
                    .tool_call_id()
                    .as_str()
                    .to_owned(),
            );
            Ok(result_for_dispatch(&dispatch, "synchronous result"))
        }

        fn cancel(
            &mut self,
            _request: EffectCancellationRequest,
        ) -> Result<EffectOutcome, RuntimePortError> {
            Ok(EffectOutcome::OutcomeUnknown)
        }
    }

    struct TerminalBatchProvider;

    impl ProviderPort for TerminalBatchProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            let assistant_item_id = AssistantItemId::new("batch-sync-assistant").unwrap();
            Ok(vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    fragment: "done".to_owned(),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: Vec::new(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: ProviderTerminal::completed().with_models(request_models()),
                },
            ])
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            Ok(ProviderCancellationOutcome::OutcomeUnknown)
        }
    }

    mod provider_retry_tests {
        use super::*;
        use crate::{ProviderFailureClass, SafeProviderError, UsageFinality, UsageSource};

        fn failure_events(attempt_id: &ModelAttemptId) -> Vec<ProviderEvent> {
            let usage = ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(3),
                Some(1),
                None,
                None,
                Some(4),
            )
            .unwrap();
            vec![
                ProviderEvent::UsageObserved {
                    attempt_id: attempt_id.clone(),
                    usage,
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::failed(
                        SafeProviderError::new(ProviderFailureClass::Overload, "overload", "503")
                            .unwrap()
                            .with_retry_advice(ProviderRetryAdvice::new(Some(1_000))),
                    ),
                },
            ]
        }

        struct Fixture {
            journal: TestJournal,
            driver: RuntimeDriver,
            ids: BatchTestIds,
            planner: BatchTestPlanner,
            authorizer: AllowBatchTools,
            approval: BatchApprovalScript,
        }

        impl Fixture {
            fn new() -> Self {
                Self {
                    journal: TestJournal {
                        projection: SessionState::new(SessionId::new("retry-session").unwrap()),
                        ledger: Vec::new(),
                    },
                    driver: RuntimeDriver::default(),
                    ids: BatchTestIds::default(),
                    planner: BatchTestPlanner,
                    authorizer: AllowBatchTools,
                    approval: BatchApprovalScript::default(),
                }
            }

            fn start(&mut self) -> ModelAttemptId {
                let RuntimeStep::ProviderDispatch { attempt_id, .. } = self
                    .driver
                    .start_turn_step(
                        &mut self.journal,
                        &mut self.ids,
                        TurnId::new("retry-turn").unwrap(),
                        "complete the task",
                    )
                    .unwrap()
                else {
                    panic!("a new Turn dispatches its first attempt");
                };
                attempt_id
            }

            fn complete(
                &mut self,
                attempt_id: ModelAttemptId,
                events: Vec<ProviderEvent>,
            ) -> RuntimeStep {
                self.driver
                    .complete_provider_dispatch_with_retry(
                        &mut self.journal,
                        &mut self.planner,
                        &mut self.authorizer,
                        &mut self.approval,
                        &mut self.ids,
                        attempt_id,
                        Ok(events),
                    )
                    .unwrap()
            }

            fn pending(&mut self) -> ModelAttemptId {
                let attempt_id = self.start();
                let step = self.complete(attempt_id.clone(), failure_events(&attempt_id));
                assert_eq!(
                    step,
                    RuntimeStep::Blocked(RuntimeProgress::ProviderRetryPending {
                        attempt_id: attempt_id.clone(),
                        advice: ProviderRetryAdvice::new(Some(1_000)),
                    })
                );
                attempt_id
            }
        }

        #[test]
        fn oversized_tool_arguments_keep_only_verified_usage_and_models() {
            let mut fixture = Fixture::new();
            let attempt_id = fixture.start();
            let tool_call_id = ToolCallId::new("oversized-call").unwrap();
            let arguments = serde_json::json!({
                "path": "x".repeat(65_537 - r#"{"path":""}"#.len())
            })
            .to_string();
            assert_eq!(arguments.len(), 65_537);
            let usage = ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(8),
                Some(3),
                None,
                None,
                Some(11),
            )
            .unwrap();
            let mut events = vec![
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "workspace.read".to_owned(),
                },
                ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    fragment: arguments.clone(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments,
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: Vec::new(),
                    tool_call_ids: vec![tool_call_id],
                },
                ProviderEvent::UsageObserved {
                    attempt_id: attempt_id.clone(),
                    usage: usage.clone(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::completed().with_models(request_models()),
                },
            ];
            let step = fixture.complete(attempt_id.clone(), events.clone());
            assert_eq!(
                step,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
            );
            let attempt = fixture.journal.projection().current_attempt().unwrap();
            assert!(attempt.tool_calls().is_empty());
            assert_eq!(attempt.usage(), &[usage]);
            let terminal = attempt.terminal_detail().unwrap();
            assert_eq!(
                terminal,
                &ProviderTerminal::completed().with_models(request_models())
            );
            let rejection = ResponseRejection::ToolArgumentsCapacityExceeded {
                actual_bytes: 65_537,
                limit_bytes: 65_536,
            };
            assert_eq!(attempt.response_rejection(), Some(rejection));

            let preflight = |events: &[ProviderEvent]| {
                fixture
                    .driver
                    .preflight_provider_events(&attempt_id, events)
            };
            assert!(matches!(
                preflight(&events[..events.len() - 1]),
                Err(RuntimeDriverError::InvalidProviderSequence(
                    "Provider batch has no terminal outcome"
                ))
            ));
            *events.last_mut().unwrap() = ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            };
            let verified = preflight(&events).unwrap();
            assert_eq!(verified.terminal, ProviderTerminal::completed());
            assert_eq!(verified.response_rejection, Some(rejection));
            assert!(verified.accepted_calls.is_empty());
            let ProviderEvent::ToolArgumentsDelta { fragment, .. } = &mut events[1] else {
                unreachable!()
            };
            fragment.replace_range(65_534..65_535, "y");
            assert!(matches!(
                preflight(&events),
                Err(RuntimeDriverError::InvalidProviderSequence(
                    "ToolCallFinalized does not match accumulated arguments"
                ))
            ));
        }

        fn continuation_events(
            attempt_id: &ModelAttemptId,
            original_input: Option<&str>,
            checkpoint: &str,
        ) -> Vec<ProviderEvent> {
            let item = AssistantItemId::new("partial-item").unwrap();
            let call = ToolCallId::new("partial-tool").unwrap();
            vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item,
                    fragment: "unfinished output".to_owned(),
                },
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call.clone(),
                    name: "workspace.read".to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call,
                    arguments: "{}".to_owned(),
                },
                ProviderEvent::UsageObserved {
                    attempt_id: attempt_id.clone(),
                    usage: ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(3),
                        Some(65_536),
                        None,
                        None,
                        Some(65_539),
                    )
                    .unwrap(),
                },
                ProviderEvent::ContinuationOffered {
                    attempt_id: attempt_id.clone(),
                    offer: ProviderContinuationOffer {
                        original_input: original_input
                            .map(|input| ProviderContinuationInput::new(input.to_owned()).unwrap()),
                        checkpoint: ProviderContinuationCheckpoint::new(checkpoint.to_owned())
                            .unwrap(),
                    },
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::incomplete("Gemini CONTINUATION").unwrap(),
                },
            ]
        }

        fn native_request(
            step: RuntimeStep,
        ) -> (
            ModelAttemptId,
            ProviderContinuationInput,
            Vec<ProviderContinuationCheckpoint>,
        ) {
            let RuntimeStep::ProviderDispatch {
                attempt_id,
                request:
                    ProviderRequest::NativeContinuation {
                        original_input,
                        checkpoints,
                        ..
                    },
            } = step
            else {
                panic!("the confirmed checkpoint must dispatch a native continuation");
            };
            (attempt_id, original_input, checkpoints)
        }

        #[test]
        fn native_retry_reuses_the_selected_checkpoint_and_extends_the_chain() {
            let mut fixture = Fixture::new();
            let first = fixture.start();
            let pending = fixture.complete(
                first.clone(),
                continuation_events(&first, Some("original"), "hop-one"),
            );
            assert_eq!(
                pending,
                RuntimeStep::Blocked(RuntimeProgress::ProviderContinuationPending {
                    checkpoint_attempt_id: first.clone(),
                })
            );
            let first_state = fixture.journal.projection().current_attempt().unwrap();
            assert!(first_state.tool_calls().is_empty());
            assert!(first_state.assistant_items().is_empty());
            assert!(first_state.provider_output_observation().is_some());

            let (failed, input, checkpoints) = native_request(
                fixture
                    .driver
                    .resume_provider_continuation(
                        &mut fixture.journal,
                        &mut fixture.ids,
                        first.clone(),
                    )
                    .unwrap(),
            );
            assert_eq!(input.as_str(), "original");
            assert_eq!(checkpoints[0].as_str(), "hop-one");
            assert!(matches!(
                fixture.complete(failed.clone(), failure_events(&failed)),
                RuntimeStep::Blocked(RuntimeProgress::ProviderRetryPending { .. })
            ));
            fixture
                .driver
                .schedule_provider_retry(
                    &mut fixture.journal,
                    &mut fixture.ids,
                    failed.clone(),
                    1_000,
                )
                .unwrap();
            let (retried, retry_input, retry_checkpoints) = native_request(
                fixture
                    .driver
                    .resume_provider_retry(&mut fixture.journal, &mut fixture.ids, failed.clone())
                    .unwrap(),
            );
            assert_eq!(retry_input, input);
            assert_eq!(retry_checkpoints, checkpoints);
            assert_eq!(
                fixture
                    .journal
                    .projection()
                    .current_attempt()
                    .unwrap()
                    .selected_checkpoint_attempt_id(),
                Some(&first)
            );
            let pending = fixture.complete(
                retried.clone(),
                continuation_events(&retried, None, "hop-two"),
            );
            assert!(matches!(
                pending,
                RuntimeStep::Blocked(RuntimeProgress::ProviderContinuationPending { .. })
            ));
            let (_, final_input, final_checkpoints) = native_request(
                fixture
                    .driver
                    .resume_provider_continuation(&mut fixture.journal, &mut fixture.ids, retried)
                    .unwrap(),
            );
            assert_eq!(final_input, input);
            assert_eq!(
                final_checkpoints
                    .iter()
                    .map(|item| item.as_str())
                    .collect::<Vec<_>>(),
                vec!["hop-one", "hop-two"]
            );
            let attempts = fixture
                .journal
                .projection()
                .current_turn()
                .unwrap()
                .attempts();
            assert_eq!(
                attempts[1].outcome(),
                Some(crate::ModelAttemptOutcome::Failed)
            );
            assert_eq!(attempts[1].selected_checkpoint_attempt_id(), Some(&first));
            assert!(attempts[1].continuation_offer().is_none());
            assert!(
                attempts[2]
                    .continuation_offer()
                    .unwrap()
                    .original_input
                    .is_none()
            );
        }

        #[test]
        fn guidance_replaces_native_continuation_even_during_retry() {
            for retry in [false, true] {
                let mut fixture = Fixture::new();
                let first = fixture.start();
                fixture.complete(
                    first.clone(),
                    continuation_events(&first, Some("original"), "hop-one"),
                );
                let failed = if retry {
                    let (attempt_id, _, _) = native_request(
                        fixture
                            .driver
                            .resume_provider_continuation(
                                &mut fixture.journal,
                                &mut fixture.ids,
                                first.clone(),
                            )
                            .unwrap(),
                    );
                    fixture.complete(attempt_id.clone(), failure_events(&attempt_id));
                    fixture
                        .driver
                        .schedule_provider_retry(
                            &mut fixture.journal,
                            &mut fixture.ids,
                            attempt_id.clone(),
                            1_000,
                        )
                        .unwrap();
                    Some(attempt_id)
                } else {
                    None
                };
                fixture
                    .driver
                    .admit_turn_guidance(
                        &fixture.journal,
                        CommandId::new("native-guidance").unwrap(),
                        TurnId::new("retry-turn").unwrap(),
                        "new guidance".to_owned(),
                    )
                    .unwrap();
                let step = match failed {
                    Some(failed) => fixture.driver.resume_provider_retry(
                        &mut fixture.journal,
                        &mut fixture.ids,
                        failed,
                    ),
                    None => fixture.driver.resume_provider_continuation(
                        &mut fixture.journal,
                        &mut fixture.ids,
                        first,
                    ),
                }
                .unwrap();
                let RuntimeStep::ProviderDispatch {
                    request: ProviderRequest::Continue { context, .. },
                    ..
                } = step
                else {
                    panic!("guidance must start an ordinary request");
                };
                assert!(context.fragments().iter().any(|fragment| matches!(
                    fragment.content(),
                    ContextFragmentContent::Text(text) | ContextFragmentContent::UserInput { text, .. }
                        if text == "new guidance"
                )));
                assert!(
                    fixture
                        .journal
                        .projection()
                        .current_attempt()
                        .unwrap()
                        .selected_checkpoint_attempt_id()
                        .is_none()
                );
            }
        }

        #[test]
        fn stopped_continuation_settles_without_resending() {
            for mode in ["offered", "unavailable", "started"] {
                let mut fixture = Fixture::new();
                let first = fixture.start();
                if mode == "unavailable" {
                    let state = fixture.journal.projection();
                    let reduction = reduce(
                        state,
                        ReducerCommand {
                            expected_revision: state.revision(),
                            action: ReducerAction::RecordProviderBatch {
                                attempt_id: first.clone(),
                                continuation_offer: None,
                                observation: None,
                                assistant_items: Vec::new(),
                                proposals: Vec::new(),
                                usage: Vec::new(),
                                diagnostics: Vec::new(),
                                terminal: ProviderTerminal::incomplete("continuation unavailable")
                                    .unwrap(),
                            },
                        },
                    )
                    .unwrap();
                    fixture.journal.projection = reduction.into_state();
                } else {
                    fixture.complete(
                        first.clone(),
                        continuation_events(&first, Some("original"), "hop-one"),
                    );
                }
                if mode == "started" {
                    fixture
                        .driver
                        .resume_provider_continuation(
                            &mut fixture.journal,
                            &mut fixture.ids,
                            first.clone(),
                        )
                        .unwrap();
                }
                RuntimeDriver::default()
                    .settle_stopped_provider_request(&mut fixture.journal, &mut fixture.ids)
                    .unwrap();
                let turn = fixture.journal.projection().current_turn().unwrap();
                assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
                assert_eq!(turn.attempts().len(), if mode == "started" { 2 } else { 1 });
                assert_eq!(
                    turn.attempts()[0].outcome(),
                    Some(crate::ModelAttemptOutcome::Incomplete)
                );
                if mode == "started" {
                    assert_eq!(
                        turn.attempts()[1].outcome(),
                        Some(crate::ModelAttemptOutcome::OutcomeUnknown)
                    );
                }
                let next = fixture
                    .driver
                    .start_turn_step(
                        &mut fixture.journal,
                        &mut fixture.ids,
                        TurnId::new("fresh-turn").unwrap(),
                        "new request",
                    )
                    .unwrap();
                assert!(matches!(
                    next,
                    RuntimeStep::ProviderDispatch {
                        request: ProviderRequest::Start { .. },
                        ..
                    }
                ));
                assert!(
                    fixture
                        .journal
                        .projection()
                        .current_attempt()
                        .unwrap()
                        .selected_checkpoint_attempt_id()
                        .is_none()
                );
            }
        }

        #[test]
        fn synchronous_completion_and_compaction_do_not_auto_continue() {
            struct RecordingCompactionJournal {
                inner: TestJournal,
                events: Vec<crate::ReducerEvent>,
            }
            impl RuntimeJournal for RecordingCompactionJournal {
                fn projection(&self) -> &SessionState {
                    self.inner.projection()
                }
                fn ledger(&self) -> &[SemanticLedgerEntry] {
                    self.inner.ledger()
                }
                fn commit(
                    &mut self,
                    command_id: CommandId,
                    expected_revision: codepursuit_protocol::Revision,
                    reduction: Reduction,
                    ledger_delta: Vec<SemanticLedgerEntry>,
                ) -> Result<JournalCommit, RuntimePortError> {
                    self.events.extend_from_slice(reduction.events());
                    self.inner
                        .commit(command_id, expected_revision, reduction, ledger_delta)
                }
            }

            let mut fixture = Fixture::new();
            let first = fixture.start();
            let step = fixture
                .driver
                .complete_provider_dispatch(
                    &mut fixture.journal,
                    &mut fixture.planner,
                    &mut fixture.authorizer,
                    &mut fixture.approval,
                    &mut fixture.ids,
                    first.clone(),
                    Ok(continuation_events(&first, Some("original"), "hop-one")),
                )
                .unwrap();
            assert_eq!(
                step,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
            );
            assert_eq!(
                fixture
                    .journal
                    .projection()
                    .current_turn()
                    .unwrap()
                    .attempts()
                    .len(),
                1
            );

            let mut journal = RecordingCompactionJournal {
                inner: fixture.journal,
                events: Vec::new(),
            };
            let attempt_id = ModelAttemptId::new("compaction-attempt").unwrap();
            let prepared = PreparedContextCompaction {
                attempt_id: attempt_id.clone(),
                covered_ledger_entries: 0,
            };
            let result = fixture.driver.complete_context_compaction(
                &mut journal,
                &mut fixture.ids,
                prepared,
                Ok(continuation_events(
                    &attempt_id,
                    Some("summary request"),
                    "summary checkpoint",
                )),
                None,
                None,
            );
            assert!(matches!(
                result,
                Err(RuntimeDriverError::ContextCompactionTerminal(_))
            ));
            assert!(matches!(journal.events.as_slice(), [
                crate::ReducerEvent::FailedContextCompactionRecorded {
                    attempt_id: observed,
                    rejection: crate::ContextCompactionRejection::AbnormalTerminal,
                    usage,
                    ..
                }
            ] if observed == &attempt_id && usage[0].output_tokens() == Some(65_536)));
            assert_eq!(
                journal
                    .projection()
                    .current_turn()
                    .unwrap()
                    .attempts()
                    .len(),
                1
            );
        }

        #[test]
        fn retry_keeps_settled_tool_and_admits_pending_guidance() {
            let (
                mut journal,
                mut driver,
                mut ids,
                mut planner,
                mut authorizer,
                mut approval,
                original_attempt,
                step,
            ) = complete_batch_test_response(&["workspace.read"], BatchApprovalScript::default());
            let RuntimeStep::EffectDispatch(dispatch) = step else {
                panic!("the Tool is dispatched once before the rejected follow-up");
            };
            let request = dispatch.request();
            let completion = result_for_dispatch(&dispatch, "retained Tool result");
            let step = driver
                .complete_effect_dispatch(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    request.attempt_id().clone(),
                    request.intent().tool_call_id().clone(),
                    request.intent().digest().clone(),
                    request.effect().effect_id().clone(),
                    Ok(completion),
                    Ok(None),
                )
                .unwrap();
            let RuntimeStep::ProviderDispatch {
                attempt_id: rejected_attempt,
                ..
            } = step
            else {
                panic!("a settled Tool produces a follow-up request");
            };
            let step = driver
                .complete_provider_dispatch_with_retry(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    rejected_attempt.clone(),
                    Ok(failure_events(&rejected_attempt)),
                )
                .unwrap();
            assert!(matches!(
                step,
                RuntimeStep::Blocked(RuntimeProgress::ProviderRetryPending { ref attempt_id, .. })
                    if attempt_id == &rejected_attempt
            ));
            let rejected = journal.projection().current_attempt().unwrap().clone();
            assert_eq!(rejected.outcome(), Some(crate::ModelAttemptOutcome::Failed));
            assert_eq!(rejected.usage().len(), 1);
            assert!(matches!(
                driver.resume_provider_retry(&mut journal, &mut ids, rejected_attempt.clone()),
                Err(RuntimeDriverError::RecoveryCannotAdvance)
            ));
            assert_eq!(
                driver
                    .schedule_provider_retry(&mut journal, &mut ids, rejected_attempt.clone(), 999)
                    .unwrap_err(),
                RuntimeDriverError::Reducer(ReducerError::ProviderRetryBeforeNotBefore)
            );
            driver
                .schedule_provider_retry(&mut journal, &mut ids, rejected_attempt.clone(), 1_000)
                .unwrap();
            assert_eq!(
                driver
                    .schedule_provider_retry(
                        &mut journal,
                        &mut ids,
                        rejected_attempt.clone(),
                        1_000
                    )
                    .unwrap_err(),
                RuntimeDriverError::Reducer(ReducerError::ProviderRetryAlreadyScheduled)
            );
            driver
                .admit_turn_guidance(
                    &journal,
                    CommandId::new("retry-guidance").unwrap(),
                    TurnId::new("batch-turn").unwrap(),
                    "include the new guidance".to_owned(),
                )
                .unwrap();
            let RuntimeStep::ProviderDispatch {
                attempt_id: retry_attempt,
                request,
            } = driver
                .resume_provider_retry(&mut journal, &mut ids, rejected_attempt.clone())
                .unwrap()
            else {
                panic!("the scheduled retry starts a new Provider attempt");
            };
            assert_ne!(retry_attempt, original_attempt);
            assert_ne!(retry_attempt, rejected_attempt);
            let ProviderRequest::Continue { context, .. } = &request else {
                panic!("a retry continues the existing Turn");
            };
            assert!(context.fragments().iter().any(|fragment| matches!(
                fragment.content(),
                ContextFragmentContent::ToolOutcome { tool_call_id, outcome, .. }
                    if tool_call_id.as_str() == "call-0"
                        && matches!(outcome, codepursuit_protocol::CanonicalToolOutcome::Effect(effect)
                            if effect.outcome == EffectOutcome::Applied)
            )));
            assert!(context.fragments().iter().any(|fragment| matches!(
                fragment.content(),
                ContextFragmentContent::Text(text) | ContextFragmentContent::UserInput { text, .. }
                    if text == "include the new guidance"
            )));
            assert!(!driver.has_pending_turn_guidance());
            let events = TerminalBatchProvider.send(request).unwrap();
            let step = driver
                .complete_provider_dispatch_with_retry(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    retry_attempt,
                    Ok(events),
                )
                .unwrap();
            assert_eq!(
                step,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
            );
            let turn = journal.projection().current_turn().unwrap();
            assert_eq!(turn.attempts().len(), 3);
            assert_eq!(turn.attempts()[0].tool_calls().len(), 1);
            assert_eq!(
                turn.attempts()[1].terminal_detail(),
                rejected.terminal_detail()
            );
            assert_eq!(turn.attempts()[1].usage(), rejected.usage());
            assert_eq!(turn.attempts()[1].retry_at_unix_ms(), Some(1_000));
            let retry = &turn.attempts()[2];
            assert!(retry.usage().is_empty());
            assert_eq!(
                retry.terminal_detail().unwrap().models(),
                Some(&request_models())
            );
        }

        #[test]
        fn retry_schedule_is_private_replayable_and_consumed_for_the_turn() {
            let mut fixture = Fixture::new();
            let attempt_id = fixture.pending();
            let before = fixture.journal.projection().clone();
            let reduction = reduce(
                &before,
                ReducerCommand {
                    expected_revision: before.revision(),
                    action: ReducerAction::ScheduleProviderRetry {
                        attempt_id: attempt_id.clone(),
                        retry_at_unix_ms: 1_500,
                    },
                },
            )
            .unwrap();
            let event = reduction.events()[0].clone();
            assert!(matches!(
                &event,
                crate::ReducerEvent::ProviderRetryScheduled {
                    attempt_id: recorded,
                    retry_at_unix_ms: 1_500,
                } if recorded == &attempt_id
            ));
            assert_eq!(event.durable_event(), None);
            let expected = reduction.into_state();
            let mut replayed = before;
            crate::reducer::apply_replayed_event(&mut replayed, &event).unwrap();
            crate::reducer::set_replayed_revision(&mut replayed, expected.revision());
            assert_eq!(replayed, expected);
            fixture.journal.projection = replayed;
            let RuntimeStep::ProviderDispatch {
                attempt_id: retry_attempt,
                ..
            } = fixture
                .driver
                .resume_provider_retry(&mut fixture.journal, &mut fixture.ids, attempt_id)
                .unwrap()
            else {
                panic!("the scheduled retry must start");
            };
            let step = fixture.complete(retry_attempt.clone(), failure_events(&retry_attempt));
            assert_eq!(
                step,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
            );
            let attempts = fixture
                .journal
                .projection()
                .current_turn()
                .unwrap()
                .attempts();
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0].retry_at_unix_ms(), Some(1_500));
            assert_eq!(attempts[1].retry_at_unix_ms(), None);
        }

        #[test]
        fn retry_not_started_and_stopped_dispatch_do_not_restore_the_schedule() {
            for not_started in [true, false] {
                let mut fixture = Fixture::new();
                let original = fixture.pending();
                fixture
                    .driver
                    .schedule_provider_retry(
                        &mut fixture.journal,
                        &mut fixture.ids,
                        original.clone(),
                        1_000,
                    )
                    .unwrap();
                let RuntimeStep::ProviderDispatch {
                    attempt_id: retry_attempt,
                    ..
                } = fixture
                    .driver
                    .resume_provider_retry(&mut fixture.journal, &mut fixture.ids, original)
                    .unwrap()
                else {
                    panic!("the scheduled retry creates an attempt");
                };
                if not_started {
                    let error = fixture
                        .driver
                        .complete_provider_dispatch_with_retry(
                            &mut fixture.journal,
                            &mut fixture.planner,
                            &mut fixture.authorizer,
                            &mut fixture.approval,
                            &mut fixture.ids,
                            retry_attempt,
                            Err(RuntimePortError::with_kind(
                                RuntimePortErrorKind::ProviderDispatchNotStarted,
                                "the dispatch grant expired",
                            )),
                        )
                        .unwrap_err();
                    assert!(matches!(
                        error,
                        RuntimeDriverError::Port {
                            boundary: "Provider send",
                            ..
                        }
                    ));
                } else {
                    RuntimeDriver::default()
                        .settle_stopped_provider_request(&mut fixture.journal, &mut fixture.ids)
                        .unwrap();
                }
                let turn = fixture.journal.projection().current_turn().unwrap();
                assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
                assert_eq!(turn.attempts().len(), 2);
                assert_eq!(turn.attempts()[0].retry_at_unix_ms(), Some(1_000));
                if not_started {
                    assert!(turn.attempts()[1].dispatch_not_started().is_some());
                    assert_eq!(turn.attempts()[1].outcome(), None);
                } else {
                    assert_eq!(
                        turn.attempts()[1].outcome(),
                        Some(crate::ModelAttemptOutcome::OutcomeUnknown)
                    );
                }
            }
        }

        #[test]
        fn interrupted_or_reopened_wait_preserves_the_original_failure() {
            for mode in [
                "interrupt",
                "reopen-interrupt",
                "reopen-before-schedule",
                "reopen-after-schedule",
            ] {
                let mut fixture = Fixture::new();
                let attempt_id = fixture.pending();
                if mode != "reopen-before-schedule" {
                    fixture
                        .driver
                        .schedule_provider_retry(
                            &mut fixture.journal,
                            &mut fixture.ids,
                            attempt_id,
                            1_000,
                        )
                        .unwrap();
                }
                let original = fixture
                    .journal
                    .projection()
                    .current_attempt()
                    .unwrap()
                    .clone();
                if matches!(mode, "interrupt" | "reopen-interrupt") {
                    fixture
                        .driver
                        .request_turn_interrupt(&mut fixture.journal, &mut fixture.ids)
                        .unwrap();
                }
                if mode == "interrupt" {
                    assert_eq!(
                        fixture
                            .driver
                            .finish_provider_retry(&mut fixture.journal, &mut fixture.ids)
                            .unwrap(),
                        RuntimeStep::Blocked(RuntimeProgress::Terminal(
                            TurnTerminalState::Interrupted
                        ))
                    );
                } else {
                    RuntimeDriver::default()
                        .settle_stopped_provider_request(&mut fixture.journal, &mut fixture.ids)
                        .unwrap();
                }
                let turn = fixture.journal.projection().current_turn().unwrap();
                assert_eq!(
                    turn.terminal(),
                    Some(if matches!(mode, "interrupt" | "reopen-interrupt") {
                        TurnTerminalState::Interrupted
                    } else {
                        TurnTerminalState::Failed
                    })
                );
                assert_eq!(turn.attempts(), &[original]);
            }
        }

        #[test]
        fn ordinary_partial_and_unknown_completions_do_not_offer_retry() {
            for mode in ["ordinary", "partial-text", "partial-tool", "unknown"] {
                let mut fixture = Fixture::new();
                let attempt_id = fixture.start();
                let mut events = failure_events(&attempt_id);
                match mode {
                    "partial-text" => {
                        let assistant_item_id = AssistantItemId::new("partial-item").unwrap();
                        events.splice(
                            0..0,
                            [
                                ProviderEvent::AssistantItemStarted {
                                    attempt_id: attempt_id.clone(),
                                    assistant_item_id: assistant_item_id.clone(),
                                },
                                ProviderEvent::AssistantTextDelta {
                                    attempt_id: attempt_id.clone(),
                                    assistant_item_id,
                                    fragment: "unfinished text".to_owned(),
                                },
                            ],
                        );
                    }
                    "partial-tool" => {
                        events.insert(
                            0,
                            ProviderEvent::ToolCallStarted {
                                attempt_id: attempt_id.clone(),
                                tool_call_id: ToolCallId::new("unfinished-call").unwrap(),
                                name: "workspace.read".to_owned(),
                            },
                        );
                    }
                    "unknown" => {
                        events = vec![
                            ProviderEvent::TransportEnded {
                                attempt_id: attempt_id.clone(),
                            },
                            ProviderEvent::Terminal {
                                attempt_id: attempt_id.clone(),
                                terminal: ProviderTerminal::abnormal_eof(),
                            },
                        ];
                    }
                    "ordinary" => {}
                    _ => unreachable!(),
                }
                let step = if mode == "ordinary" {
                    fixture
                        .driver
                        .complete_provider_dispatch(
                            &mut fixture.journal,
                            &mut fixture.planner,
                            &mut fixture.authorizer,
                            &mut fixture.approval,
                            &mut fixture.ids,
                            attempt_id,
                            Ok(events),
                        )
                        .unwrap()
                } else {
                    fixture.complete(attempt_id, events)
                };
                assert_eq!(
                    step,
                    RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed)),
                    "{mode}"
                );
                let attempt = fixture.journal.projection().current_attempt().unwrap();
                assert_eq!(attempt.retry_at_unix_ms(), None, "{mode}");
                assert_eq!(
                    attempt.outcome(),
                    Some(if mode == "unknown" {
                        crate::ModelAttemptOutcome::OutcomeUnknown
                    } else {
                        crate::ModelAttemptOutcome::Failed
                    }),
                    "{mode}"
                );
                assert!(attempt.assistant_items().is_empty(), "{mode}");
                assert!(attempt.tool_calls().is_empty(), "{mode}");
            }
        }
    }

    #[test]
    fn independent_read_pair_waits_for_each_approval_before_starting_either_effect() {
        let (journal, _, _, _, _, approval, _, step) = complete_batch_test_response(
            &["read", "read"],
            BatchApprovalScript {
                pending_call: Some("call-1".to_owned()),
                denied_call: None,
            },
        );

        assert!(matches!(
            step,
            RuntimeStep::Blocked(RuntimeProgress::ApprovalPending { tool_call_id, .. })
                if tool_call_id == ToolCallId::new("call-1").unwrap()
        ));
        let calls = journal.projection().current_attempt().unwrap().tool_calls();
        assert!(calls.iter().all(|call| call.effects().is_empty()));
        assert_eq!(
            calls[0].approval().and_then(|approval| approval.decision()),
            Some(ApprovalDecision::AllowOnce)
        );
        assert_eq!(
            calls[1].approval().and_then(|approval| approval.decision()),
            None
        );
        assert_eq!(
            approval.pending_call.as_deref(),
            Some("call-1"),
            "the later approval is the outstanding user decision"
        );
    }

    #[test]
    fn independent_read_batch_is_width_two_and_preserves_proposal_order() {
        let (journal, _, _, _, _, _, _, step) =
            complete_batch_test_response(&["read", "read", "read"], BatchApprovalScript::default());
        let RuntimeStep::ParallelEffectDispatch(dispatches) = step else {
            panic!("two consecutive eligible reads return one parallel batch");
        };
        assert_eq!(dispatches.len(), 2);
        assert_eq!(
            dispatches
                .iter()
                .map(|dispatch| dispatch.request().intent().tool_call_id().as_str())
                .collect::<Vec<_>>(),
            vec!["call-0", "call-1"]
        );
        let calls = journal.projection().current_attempt().unwrap().tool_calls();
        assert!(
            calls[0]
                .effect()
                .is_some_and(|effect| effect.phase() == ToolEffectPhase::Started)
        );
        assert!(
            calls[1]
                .effect()
                .is_some_and(|effect| effect.phase() == ToolEffectPhase::Started)
        );
        assert!(calls[2].intent().is_none());
        assert!(calls[2].effects().is_empty());
    }

    #[test]
    fn write_and_unknown_calls_keep_the_existing_sequential_boundary() {
        for names in [["write", "read", "read"], ["unknown", "read", "read"]] {
            let (journal, _, _, _, _, _, _, step) =
                complete_batch_test_response(&names, BatchApprovalScript::default());
            let RuntimeStep::EffectDispatch(dispatch) = step else {
                panic!("a write or unknown tool remains the single next dispatch");
            };
            assert_eq!(
                dispatch.request().intent().tool_call_id().as_str(),
                "call-0"
            );
            let calls = journal.projection().current_attempt().unwrap().tool_calls();
            assert!(
                calls[0]
                    .effect()
                    .is_some_and(|effect| effect.phase() == ToolEffectPhase::Started)
            );
            assert!(calls[1].intent().is_none());
            assert!(calls[2].intent().is_none());
        }
    }

    #[test]
    fn denied_second_member_does_not_commit_its_result_ahead_of_the_first() {
        let (journal, _, _, _, _, _, _, step) = complete_batch_test_response(
            &["read", "read"],
            BatchApprovalScript {
                pending_call: None,
                denied_call: Some("call-1".to_owned()),
            },
        );
        let RuntimeStep::EffectDispatch(dispatch) = step else {
            panic!("the approved first read continues as a single dispatch");
        };
        assert_eq!(
            dispatch.request().intent().tool_call_id().as_str(),
            "call-0"
        );
        let calls = journal.projection().current_attempt().unwrap().tool_calls();
        assert!(
            calls[0]
                .effect()
                .is_some_and(|effect| effect.phase() == ToolEffectPhase::Started)
        );
        assert!(calls[1].effects().is_empty());
        assert_eq!(
            calls[1].approval().and_then(|approval| approval.decision()),
            Some(ApprovalDecision::Deny)
        );
        assert!(calls[1].committed_outcome().is_none());
    }

    #[test]
    fn result_records_can_arrive_reversed_but_outcomes_finalize_in_proposal_order() {
        let (mut journal, mut driver, mut ids, mut planner, mut authorizer, mut approval, _, step) =
            complete_batch_test_response(&["read", "read"], BatchApprovalScript::default());
        let RuntimeStep::ParallelEffectDispatch(dispatches) = step else {
            panic!("two eligible reads form a batch");
        };
        driver
            .record_effect_dispatch_result(
                &mut journal,
                &mut ids,
                dispatches[1].request().attempt_id().clone(),
                dispatches[1].request().intent().tool_call_id().clone(),
                dispatches[1].request().intent().digest().clone(),
                dispatches[1].request().effect().effect_id().clone(),
                Ok(result_for_dispatch(&dispatches[1], "second")),
            )
            .unwrap();
        let calls = journal.projection().current_attempt().unwrap().tool_calls();
        assert!(calls.iter().all(|call| call.committed_outcome().is_none()));
        assert_eq!(
            calls[0].effect().unwrap().phase(),
            ToolEffectPhase::Started,
            "the sibling stays in flight while the first result is recorded"
        );
        assert_eq!(
            calls[1].effect().unwrap().phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );

        driver
            .record_effect_dispatch_result(
                &mut journal,
                &mut ids,
                dispatches[0].request().attempt_id().clone(),
                dispatches[0].request().intent().tool_call_id().clone(),
                dispatches[0].request().intent().digest().clone(),
                dispatches[0].request().effect().effect_id().clone(),
                Ok(result_for_dispatch(&dispatches[0], "first")),
            )
            .unwrap();
        assert!(
            journal
                .projection()
                .current_attempt()
                .unwrap()
                .tool_calls()
                .iter()
                .all(|call| call.committed_outcome().is_none())
        );

        assert!(matches!(
            driver
                .advance_after_effect_batch(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    Ok(None),
                )
                .unwrap(),
            RuntimeStep::ProviderDispatch { .. }
        ));
        let outcomes = journal
            .ledger
            .iter()
            .filter_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { tool_call_id, .. } => {
                    Some(tool_call_id.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes, vec!["call-0", "call-1"]);
    }

    #[test]
    fn context_update_failure_preserves_unknown_parallel_effect() {
        use codepursuit_protocol::CanonicalToolOutcome;

        for (web_outcome, expected_terminal) in [
            (
                EffectOutcome::OutcomeUnknown,
                TurnTerminalState::RecoveryRequired,
            ),
            (EffectOutcome::Applied, TurnTerminalState::Failed),
        ] {
            let (
                mut journal,
                mut driver,
                mut ids,
                mut planner,
                mut authorizer,
                mut approval,
                _,
                step,
            ) = complete_batch_test_response(
                &["workspace.read", "web.fetch"],
                BatchApprovalScript::default(),
            );
            let RuntimeStep::ParallelEffectDispatch(dispatches) = step else {
                panic!("workspace.read and web.fetch must be dispatched as a pair");
            };
            assert_eq!(dispatches.len(), 2);
            assert_eq!(
                dispatches[0].request().intent().normalized_operation(),
                "workspace.read"
            );
            assert_eq!(
                dispatches[0].request().intent().normalized_arguments(),
                r#"{"path":"nested/file.txt"}"#
            );
            assert_eq!(
                dispatches[1].request().intent().normalized_operation(),
                "web.fetch"
            );
            assert_eq!(
                dispatches[1].request().effect().recovery(),
                &EffectRecovery::ManualRecovery
            );
            let calls = journal.projection().current_attempt().unwrap().tool_calls();
            assert_eq!(
                calls[1].approval().and_then(|approval| approval.decision()),
                Some(ApprovalDecision::AllowOnce)
            );

            // The web request may complete first, but the batch settles in proposal order.
            let web_detail = if web_outcome == EffectOutcome::OutcomeUnknown {
                "web.fetch response lost after request bytes were sent"
            } else {
                "web.fetch response received"
            };
            for (index, outcome, detail) in [
                (1, web_outcome, web_detail),
                (0, EffectOutcome::Applied, "nested file content"),
            ] {
                let request = dispatches[index].request();
                driver
                    .record_effect_dispatch_result(
                        &mut journal,
                        &mut ids,
                        request.attempt_id().clone(),
                        request.intent().tool_call_id().clone(),
                        request.intent().digest().clone(),
                        request.effect().effect_id().clone(),
                        Ok(ToolHandlerReturn::new(
                            request.effect().effect_id().clone(),
                            outcome,
                            ToolResult::text(
                                detail,
                                codepursuit_protocol::ToolResultSensitivity::Public,
                                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                            )
                            .unwrap(),
                        )),
                    )
                    .unwrap();
            }

            let source = RuntimePortError::with_kind(
                RuntimePortErrorKind::WorkspaceInstructionsRejected,
                "Workspace text nested/AGENTS.md is not valid UTF-8",
            );
            let error = driver
                .advance_after_effect_batch(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    Err(source.clone()),
                )
                .unwrap_err();
            assert_eq!(
                error,
                RuntimeDriverError::Port {
                    boundary: "Workspace instructions",
                    source
                }
            );

            let committed = journal
                .ledger()
                .iter()
                .filter_map(|entry| match entry {
                    SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                        tool_call_id,
                        outcome,
                        ..
                    } => {
                        let CanonicalToolOutcome::Effect(effect) = outcome else {
                            panic!("each completed dispatch must have a single effect outcome");
                        };
                        Some((
                            tool_call_id.as_str(),
                            effect.outcome,
                            effect.result.as_ref().unwrap().content().as_str(),
                        ))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                committed,
                vec![
                    ("call-0", EffectOutcome::Applied, "nested file content"),
                    ("call-1", web_outcome, web_detail),
                ]
            );
            assert_eq!(
                journal.projection().current_turn().unwrap().terminal(),
                Some(expected_terminal)
            );

            let mut reopened_driver = RuntimeDriver::default();
            let recovery = reopened_driver
                .recover_turn_step(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                )
                .unwrap();
            assert!(
                matches!(recovery, RuntimeStep::Blocked(RuntimeProgress::Terminal(terminal)) if terminal == expected_terminal)
            );
            if web_outcome == EffectOutcome::OutcomeUnknown {
                let before = journal.projection().revision();
                assert!(matches!(
                    reopened_driver.prepare_context_compaction(&journal, &mut ids, None),
                    Err(RuntimeDriverError::ContextCompactionUnavailable)
                ));
                let next = reopened_driver.start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("attempted-continuation").unwrap(),
                    "try to continue",
                );
                assert!(matches!(
                    next,
                    Err(RuntimeDriverError::Reducer(
                        ReducerError::TurnRequiresRecovery
                    ))
                ));
                assert_eq!(journal.projection().revision(), before);
            }
        }
    }

    #[test]
    fn synchronous_runtime_consumes_the_entire_parallel_step_in_order() {
        let (mut journal, mut driver, mut ids, mut planner, mut authorizer, mut approval, _, step) =
            complete_batch_test_response(&["read", "read"], BatchApprovalScript::default());
        assert!(matches!(step, RuntimeStep::ParallelEffectDispatch(_)));
        let mut provider = TerminalBatchProvider;
        let mut executor = BatchRecordingExecutor::default();
        let progress = driver
            .drive_step_sync(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                step,
            )
            .unwrap();
        assert_eq!(
            progress,
            RuntimeProgress::Terminal(TurnTerminalState::Committed)
        );
        assert_eq!(executor.executed_calls, vec!["call-0", "call-1"]);
    }

    #[test]
    fn interrupted_undispatched_provider_has_a_local_terminal_without_transport_end() {
        let mut journal = TestJournal {
            projection: SessionState::new(SessionId::new("unsent-interrupt-session").unwrap()),
            ledger: Vec::new(),
        };
        let mut driver = RuntimeDriver::default();
        let mut ids = BatchTestIds::default();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("unsent-interrupt-turn").unwrap(),
                "inspect the task",
            )
            .unwrap()
        else {
            panic!("the new Turn must have a pending Provider dispatch");
        };
        driver
            .request_turn_interrupt(&mut journal, &mut ids)
            .unwrap();
        let mut planner = BatchTestPlanner;
        let mut authorizer = AllowBatchTools;
        let mut approval = BatchApprovalScript::default();
        let step = driver
            .cancel_undispatched_provider_dispatch(&mut journal, &mut ids, attempt_id)
            .unwrap();
        assert!(matches!(
            step,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Interrupted))
        ));
        let attempt = journal.projection().current_attempt().unwrap();
        assert!(!attempt.transport_ended());
        assert_eq!(
            attempt.outcome(),
            Some(crate::ModelAttemptOutcome::Cancelled)
        );
        assert_eq!(
            attempt.terminal_detail().and_then(ProviderTerminal::cause),
            Some(&crate::ProviderTerminalCause::NotDispatched)
        );
        let recovered = driver
            .recover_turn_step(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
            )
            .unwrap();
        assert!(matches!(
            recovered,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Interrupted))
        ));
    }

    #[test]
    fn interrupt_recovery_distinguishes_local_undispatched_fact_from_unknown() {
        for not_dispatched in [true, false] {
            let mut journal = TestJournal {
                projection: SessionState::new(SessionId::new("unsent-cutpoint-session").unwrap()),
                ledger: Vec::new(),
            };
            let mut driver = RuntimeDriver::default();
            let mut ids = BatchTestIds::default();
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
                .start_turn_step(
                    &mut journal,
                    &mut ids,
                    TurnId::new("unsent-cutpoint-turn").unwrap(),
                    "inspect the task",
                )
                .unwrap()
            else {
                panic!("the new Turn must have a pending Provider dispatch");
            };
            driver
                .request_turn_interrupt(&mut journal, &mut ids)
                .unwrap();
            if not_dispatched {
                journal.projection = apply_test_action(
                    journal.projection.clone(),
                    ReducerAction::RecordProviderTerminalDetail {
                        attempt_id,
                        terminal: ProviderTerminal::not_dispatched(),
                    },
                );
            }
            let mut planner = BatchTestPlanner;
            let mut authorizer = AllowBatchTools;
            let mut approval = BatchApprovalScript::default();
            let recovered = driver.recover_turn_step(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
            );
            assert!(recovered.is_ok(), "{recovered:?}");
            let attempt = journal.projection().current_attempt().unwrap();
            if not_dispatched {
                assert!(!attempt.transport_ended());
                assert_eq!(
                    attempt.outcome(),
                    Some(crate::ModelAttemptOutcome::Cancelled)
                );
                assert_eq!(
                    attempt.terminal_detail().and_then(ProviderTerminal::cause),
                    Some(&crate::ProviderTerminalCause::NotDispatched)
                );
            } else {
                assert_eq!(
                    attempt.outcome(),
                    Some(crate::ModelAttemptOutcome::OutcomeUnknown)
                );
                assert_eq!(
                    attempt.terminal_detail().and_then(ProviderTerminal::cause),
                    Some(&crate::ProviderTerminalCause::UnconfirmedCancellation)
                );
            }
        }
    }

    #[test]
    fn interrupt_after_one_batch_result_recovers_the_started_sibling_as_unknown() {
        let (mut journal, mut driver, mut ids, mut planner, mut authorizer, mut approval, _, step) =
            complete_batch_test_response(&["read", "read"], BatchApprovalScript::default());
        let RuntimeStep::ParallelEffectDispatch(dispatches) = step else {
            panic!("two eligible reads form a batch");
        };
        driver
            .record_effect_dispatch_result(
                &mut journal,
                &mut ids,
                dispatches[1].request().attempt_id().clone(),
                dispatches[1].request().intent().tool_call_id().clone(),
                dispatches[1].request().intent().digest().clone(),
                dispatches[1].request().effect().effect_id().clone(),
                Ok(result_for_dispatch(&dispatches[1], "second")),
            )
            .unwrap();
        driver
            .request_turn_interrupt(&mut journal, &mut ids)
            .unwrap();

        let mut reopened_driver = RuntimeDriver::default();
        let progress = reopened_driver
            .recover_turn_step(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
            )
            .unwrap();
        assert!(matches!(
            progress,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::RecoveryRequired
            ))
        ));
        let calls = journal.projection().current_attempt().unwrap().tool_calls();
        assert_eq!(
            calls[0].effect().unwrap().phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::OutcomeUnknown)
        );
        assert_eq!(
            calls[1].effect().unwrap().phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );
        let outcomes = journal
            .ledger
            .iter()
            .filter_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { tool_call_id, .. } => {
                    Some(tool_call_id.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes, vec!["call-0", "call-1"]);
    }
}
