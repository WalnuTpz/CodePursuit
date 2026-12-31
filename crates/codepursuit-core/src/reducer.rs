use crate::mutation::{
    MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationConflictReason, ManagedMutationRecordV1,
    ManagedMutationRecoveryReason, ManagedMutationSettlement, ManagedMutationStatus,
};
use crate::provider::{
    ProviderContinuationCheckpoint, ProviderContinuationInput, ProviderContinuationOffer,
    ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderRequestModels, ProviderTerminal,
    ProviderUsage, UsageFinality,
};
use crate::tool::{
    ApprovalState, AuthorizationDecision, IntentDigest, ToolCallState, ToolEffectPhase,
    ToolEffectState, ToolIntent, ToolPrincipalKind, ToolProposal, is_approval_free_builtin_intent,
    is_builtin_user_interaction_intent,
};
use crate::{
    CommittedAssistantItem, ContextSummary, MAX_CONTEXT_FRAGMENT_BYTES, ProviderOutputObservation,
    ProviderOutputObservationMetadata,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequestedPayload, ApprovalResolvedPayload,
    AssistantItemCommittedPayload, AssistantItemId, CanonicalToolOutcome, ContextCompactedPayload,
    ContextEpoch, DurableEvent, EffectDisposition, EffectExecutionStartedPayload, EffectId,
    EffectNotExecuted, EffectNotExecutedReason, EffectOutcome, EffectOutcomeRecordedPayload,
    EffectPreparedPayload, EffectToolOutcome, EffectsToolOutcome,
    LocalShellOutcomeCommittedPayload, LocalShellStartedPayload, ModelAttemptId,
    ModelAttemptStartedPayload, NotExecutedToolOutcome, RecoveryRequiredPayload,
    ReviewOutcomeCommittedPayload, ReviewStartedPayload, Revision, SessionId, ToolCallId,
    ToolNotExecutedReason, ToolOutcomeCommittedPayload, ToolProposalRecordedPayload, ToolResult,
    TurnCommitStartedPayload, TurnCommittedPayload, TurnFailedPayload, TurnFailureReason, TurnId,
    TurnInterruptedPayload, TurnStartedPayload, WorkspaceMutationAppliedPayload,
    WorkspaceMutationFinalizedPayload, WorkspaceMutationPreparedPayload,
};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

const MAX_PROVIDER_USAGE_FACTS_PER_ATTEMPT: usize = 16;
const MAX_PROVIDER_DIAGNOSTICS_PER_ATTEMPT: usize = 32;

pub const MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES: usize = 1024;

/// A locally established fact that an accepted model attempt was not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDispatchNotStarted {
    reason: String,
    truncated: bool,
}

impl ProviderDispatchNotStarted {
    /// Construct a previously bounded fact, such as one decoded from storage.
    pub fn new(reason: impl Into<String>, truncated: bool) -> Result<Self, &'static str> {
        let reason = reason.into();
        if reason.len() > MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES {
            return Err("Provider dispatch-not-started reason exceeds 1024 bytes");
        }
        Ok(Self { reason, truncated })
    }

    pub(crate) fn from_detail(detail: &str) -> Self {
        let truncated = detail.len() > MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES;
        let mut end = detail
            .len()
            .min(MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            reason: detail[..end].to_owned(),
            truncated,
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptOutcome {
    Completed,
    Incomplete,
    Refused,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseRejection {
    ReplayCapacityExceeded {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    AssistantTextCapacityExceeded {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    ToolArgumentsCapacityExceeded {
        actual_bytes: usize,
        limit_bytes: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextCompactionRejection {
    AbnormalTerminal,
    ToolCallsProposed,
    EmptySummary,
    SummaryTooLarge,
    CandidateContextBudgetExceeded,
    ResponseRejected(ResponseRejection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnTerminalState {
    Committed,
    Interrupted,
    Failed,
    RecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnLifecycle {
    Active,
    Interrupting,
    Committing,
    Terminal(TurnTerminalState),
}

/// One rendered rule from the request that produced this batch of tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRuleDigest {
    pub directory: Option<crate::WorkspaceRelativePathV1>,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAttemptState {
    id: ModelAttemptId,
    request_rules: Option<std::sync::Arc<[RequestRuleDigest]>>,
    selected_checkpoint_attempt_id: Option<ModelAttemptId>,
    continuation_offer: Option<ProviderContinuationOffer>,
    transport_ended: bool,
    outcome: Option<ModelAttemptOutcome>,
    terminal_detail: Option<ProviderTerminal>,
    response_rejection: Option<ResponseRejection>,
    dispatch_not_started: Option<ProviderDispatchNotStarted>,
    retry_at_unix_ms: Option<u64>,
    usage: Vec<ProviderUsage>,
    diagnostics: Vec<ProviderDiagnostic>,
    provider_output_observation: Option<ProviderOutputObservationMetadata>,
    assistant_items: Vec<AssistantItemId>,
    tool_calls: Vec<ToolCallState>,
}

impl ModelAttemptState {
    pub fn request_rules(&self) -> Option<&[RequestRuleDigest]> {
        self.request_rules.as_deref()
    }

    pub fn id(&self) -> &ModelAttemptId {
        &self.id
    }

    pub fn selected_checkpoint_attempt_id(&self) -> Option<&ModelAttemptId> {
        self.selected_checkpoint_attempt_id.as_ref()
    }

    pub fn continuation_offer(&self) -> Option<&ProviderContinuationOffer> {
        self.continuation_offer.as_ref()
    }

    pub fn transport_ended(&self) -> bool {
        self.transport_ended
    }

    pub fn outcome(&self) -> Option<ModelAttemptOutcome> {
        self.outcome
    }

    pub fn terminal_detail(&self) -> Option<&ProviderTerminal> {
        self.terminal_detail.as_ref()
    }

    pub fn response_rejection(&self) -> Option<ResponseRejection> {
        self.response_rejection
    }

    pub fn dispatch_not_started(&self) -> Option<&ProviderDispatchNotStarted> {
        self.dispatch_not_started.as_ref()
    }

    pub fn retry_at_unix_ms(&self) -> Option<u64> {
        self.retry_at_unix_ms
    }

    pub fn usage(&self) -> &[ProviderUsage] {
        &self.usage
    }

    pub fn diagnostics(&self) -> &[ProviderDiagnostic] {
        &self.diagnostics
    }

    pub fn provider_output_observation(&self) -> Option<&ProviderOutputObservationMetadata> {
        self.provider_output_observation.as_ref()
    }

    pub fn assistant_items(&self) -> &[AssistantItemId] {
        &self.assistant_items
    }

    pub fn tool_calls(&self) -> &[ToolCallState] {
        &self.tool_calls
    }

    pub(crate) fn is_settled_tool_cycle(&self) -> bool {
        self.transport_ended
            && self.outcome == Some(ModelAttemptOutcome::Completed)
            && !self.tool_calls.is_empty()
            && self.tool_calls.iter().all(|tool_call| {
                tool_call.committed_outcome.is_some() && !tool_call.has_unknown_effect_outcome()
            })
    }

    fn is_closed(&self) -> bool {
        self.outcome.is_some()
            && (self.transport_ended
                || self.outcome == Some(ModelAttemptOutcome::Cancelled)
                    && matches!(
                        self.terminal_detail
                            .as_ref()
                            .and_then(ProviderTerminal::cause),
                        Some(crate::ProviderTerminalCause::NotDispatched)
                    ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnState {
    id: TurnId,
    lifecycle: TurnLifecycle,
    failure_reason: Option<TurnFailureReason>,
    attempts: Vec<ModelAttemptState>,
    review: Option<ReviewState>,
    local_shell: Option<LocalShellState>,
}

/// Durable state for a direct read-only review Turn. It lets the owner
/// distinguish a live review from an ordinary coding Turn without inventing a
/// model attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewState {
    started: ReviewStartedPayload,
    outcome: Option<ReviewOutcomeCommittedPayload>,
}

impl ReviewState {
    pub fn started(&self) -> &ReviewStartedPayload {
        &self.started
    }

    pub fn outcome(&self) -> Option<&ReviewOutcomeCommittedPayload> {
        self.outcome.as_ref()
    }
}

/// Durable state for a user-originated local shell Turn. Shell Turns do not
/// fabricate model attempts or Provider calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalShellState {
    started: LocalShellStartedPayload,
    outcome: Option<LocalShellOutcomeCommittedPayload>,
}

impl LocalShellState {
    pub fn started(&self) -> &LocalShellStartedPayload {
        &self.started
    }

    pub fn outcome(&self) -> Option<&LocalShellOutcomeCommittedPayload> {
        self.outcome.as_ref()
    }
}

impl TurnState {
    pub fn id(&self) -> &TurnId {
        &self.id
    }

    pub fn lifecycle(&self) -> TurnLifecycle {
        self.lifecycle
    }

    pub fn terminal(&self) -> Option<TurnTerminalState> {
        match self.lifecycle {
            TurnLifecycle::Terminal(terminal) => Some(terminal),
            TurnLifecycle::Active | TurnLifecycle::Interrupting | TurnLifecycle::Committing => None,
        }
    }

    pub fn failure_reason(&self) -> Option<TurnFailureReason> {
        self.failure_reason
    }

    pub fn attempts(&self) -> &[ModelAttemptState] {
        &self.attempts
    }

    pub(crate) fn continuation_chain(
        &self,
        checkpoint_attempt_id: &ModelAttemptId,
    ) -> Option<(
        ProviderContinuationInput,
        Vec<ProviderContinuationCheckpoint>,
    )> {
        let attempts: HashMap<_, _> = self
            .attempts
            .iter()
            .enumerate()
            .map(|(index, attempt)| (&attempt.id, (index, attempt)))
            .collect();
        let &(mut index, mut attempt) = attempts.get(checkpoint_attempt_id)?;
        let mut checkpoints = Vec::new();
        loop {
            if !attempt.is_closed() || attempt.outcome != Some(ModelAttemptOutcome::Incomplete) {
                return None;
            }
            let offer = attempt.continuation_offer.as_ref()?;
            checkpoints.push(offer.checkpoint.clone());
            match (
                &offer.original_input,
                &attempt.selected_checkpoint_attempt_id,
            ) {
                (Some(input), None) => {
                    checkpoints.reverse();
                    return Some((input.clone(), checkpoints));
                }
                (None, Some(previous_id)) => {
                    let &(previous_index, previous) = attempts.get(previous_id)?;
                    if previous_index >= index {
                        return None;
                    }
                    index = previous_index;
                    attempt = previous;
                }
                _ => return None,
            }
        }
    }

    pub(crate) fn retry_failure(
        &self,
        attempt_id: &ModelAttemptId,
    ) -> Option<crate::ProviderRetryAdvice> {
        let attempt = self.attempts.last()?;
        if attempt.id() != attempt_id
            || !attempt.is_closed()
            || attempt.outcome != Some(ModelAttemptOutcome::Failed)
            || attempt.response_rejection.is_some()
            || attempt.dispatch_not_started.is_some()
            || !attempt.assistant_items.is_empty()
            || !attempt.tool_calls.is_empty()
            || self.attempts.iter().any(|attempt| {
                !attempt.is_closed()
                    || attempt.outcome == Some(ModelAttemptOutcome::OutcomeUnknown)
                    || attempt.tool_calls.iter().any(|tool_call| {
                        tool_call.committed_outcome().is_none()
                            || tool_call.has_unknown_effect_outcome()
                    })
            })
        {
            return None;
        }
        match attempt.terminal_detail.as_ref()?.cause()? {
            crate::ProviderTerminalCause::Failure(error) => error.retry_advice().copied(),
            _ => None,
        }
    }

    pub fn review(&self) -> Option<&ReviewState> {
        self.review.as_ref()
    }

    pub fn local_shell(&self) -> Option<&LocalShellState> {
        self.local_shell.as_ref()
    }

    pub fn is_review(&self) -> bool {
        self.review.is_some()
    }

    pub(crate) fn latest_tool_cycle_is_settled(&self) -> bool {
        self.attempts
            .last()
            .is_some_and(ModelAttemptState::is_settled_tool_cycle)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionState {
    session_id: SessionId,
    revision: Revision,
    context_epoch: ContextEpoch,
    compacted_ledger_entries: u64,
    current_turn: Option<TurnState>,
    used_turn_ids: HashSet<TurnId>,
    used_attempt_ids: HashSet<ModelAttemptId>,
    managed_mutations: Vec<ManagedMutationRecordV1>,
    managed_mutation_phases: Vec<crate::mutation::ManagedMutationPhase>,
    managed_mutation_settlements: Vec<Option<ManagedMutationSettlement>>,
}

impl SessionState {
    pub fn new(session_id: SessionId) -> Self {
        Self::new_with_context(session_id, ContextEpoch(0), 0)
    }

    pub fn new_with_context(
        session_id: SessionId,
        context_epoch: ContextEpoch,
        compacted_ledger_entries: u64,
    ) -> Self {
        Self {
            session_id,
            revision: Revision(0),
            context_epoch,
            compacted_ledger_entries,
            current_turn: None,
            used_turn_ids: HashSet::new(),
            used_attempt_ids: HashSet::new(),
            managed_mutations: Vec::new(),
            managed_mutation_phases: Vec::new(),
            managed_mutation_settlements: Vec::new(),
        }
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn context_epoch(&self) -> ContextEpoch {
        self.context_epoch
    }

    pub fn compacted_ledger_entries(&self) -> u64 {
        self.compacted_ledger_entries
    }

    pub fn current_turn(&self) -> Option<&TurnState> {
        self.current_turn.as_ref()
    }

    pub fn current_attempt(&self) -> Option<&ModelAttemptState> {
        self.current_turn()?.attempts.last()
    }

    pub(crate) fn has_stopped_provider_request(&self) -> bool {
        let Some(turn) = &self.current_turn else {
            return false;
        };
        if !matches!(
            turn.lifecycle,
            TurnLifecycle::Active | TurnLifecycle::Terminal(TurnTerminalState::RecoveryRequired)
        ) {
            return false;
        }
        let Some(attempt) = turn.attempts.last() else {
            return false;
        };
        attempt.tool_calls.is_empty()
            && matches!(
                attempt.outcome,
                None | Some(ModelAttemptOutcome::OutcomeUnknown)
            )
            && turn
                .attempts
                .iter()
                .rev()
                .skip(1)
                .all(|previous| previous.is_closed())
            && turn
                .attempts
                .iter()
                .flat_map(|attempt| &attempt.tool_calls)
                .all(|tool| tool.committed_outcome.is_some() && !tool.has_unknown_effect_outcome())
            && self.managed_mutation_states().all(|(_, status, _)| {
                matches!(
                    status,
                    ManagedMutationStatus::Finalized | ManagedMutationStatus::Conflict
                )
            })
    }

    pub fn managed_mutations(&self) -> &[ManagedMutationRecordV1] {
        &self.managed_mutations
    }

    pub fn managed_mutation_states(
        &self,
    ) -> impl DoubleEndedIterator<
        Item = (
            &ManagedMutationRecordV1,
            ManagedMutationStatus,
            Option<ManagedMutationSettlement>,
        ),
    > + ExactSizeIterator
    + '_ {
        self.managed_mutations
            .iter()
            .zip(self.managed_mutation_phases.iter().copied())
            .zip(self.managed_mutation_settlements.iter().copied())
            .map(|((record, phase), settlement)| {
                (
                    record,
                    managed_mutation_status_from(phase, settlement),
                    settlement,
                )
            })
    }

    pub fn managed_mutation_phase(
        &self,
        mutation_id: &codepursuit_protocol::WorkspaceMutationId,
    ) -> Option<crate::mutation::ManagedMutationPhase> {
        self.managed_mutations
            .iter()
            .position(|record| record.mutation_id() == mutation_id)
            .map(|index| self.managed_mutation_phases[index])
    }

    pub fn managed_mutation_status(
        &self,
        mutation_id: &codepursuit_protocol::WorkspaceMutationId,
    ) -> Option<ManagedMutationStatus> {
        self.managed_mutation_states()
            .find_map(|(record, status, _)| (record.mutation_id() == mutation_id).then_some(status))
    }

    pub fn managed_mutation_settlement(
        &self,
        mutation_id: &codepursuit_protocol::WorkspaceMutationId,
    ) -> Option<ManagedMutationSettlement> {
        self.managed_mutation_states()
            .find_map(|(record, _, settlement)| {
                (record.mutation_id() == mutation_id).then_some(settlement)
            })
            .flatten()
    }
}

fn managed_mutation_status_from(
    phase: crate::mutation::ManagedMutationPhase,
    settlement: Option<ManagedMutationSettlement>,
) -> ManagedMutationStatus {
    settlement
        .map(|settlement| match settlement {
            ManagedMutationSettlement::Conflict(_) => ManagedMutationStatus::Conflict,
            ManagedMutationSettlement::RecoveryRequired(_) => {
                ManagedMutationStatus::RecoveryRequired
            }
        })
        .unwrap_or(match phase {
            crate::mutation::ManagedMutationPhase::Prepared => ManagedMutationStatus::Prepared,
            crate::mutation::ManagedMutationPhase::Applied => ManagedMutationStatus::Applied,
            crate::mutation::ManagedMutationPhase::Finalized => ManagedMutationStatus::Finalized,
        })
}

fn managed_mutation_touches_path(
    record: &ManagedMutationRecordV1,
    path: &crate::mutation::WorkspaceRelativePathV1,
) -> bool {
    record.relative_target() == path || record.move_destination() == Some(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReducerCommand {
    pub expected_revision: Revision,
    pub action: ReducerAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReducerAction {
    StartTurn {
        turn_id: TurnId,
    },
    StartReview {
        review: ReviewStartedPayload,
    },
    CompleteReview {
        review: ReviewOutcomeCommittedPayload,
    },
    StartLocalShell {
        shell: LocalShellStartedPayload,
    },
    CompleteLocalShell {
        shell: LocalShellOutcomeCommittedPayload,
    },
    StartModelAttempt {
        attempt_id: ModelAttemptId,
    },
    StartNativeContinuation {
        attempt_id: ModelAttemptId,
        checkpoint_attempt_id: ModelAttemptId,
    },
    ScheduleProviderRetry {
        attempt_id: ModelAttemptId,
        retry_at_unix_ms: u64,
    },
    /// Accept one additional user input for the active ordinary Turn and
    /// start the following model attempt in the same journal transaction.
    /// The input itself lives in the semantic ledger delta; this action only
    /// carries the reducer identity needed to validate the transition.
    AcceptTurnInputAndStartModelAttempt {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
    },
    RecordProviderDispatchNotStartedAndFail {
        attempt_id: ModelAttemptId,
        dispatch_not_started: ProviderDispatchNotStarted,
    },
    RecordProviderTransportEnded {
        attempt_id: ModelAttemptId,
    },
    RecordModelAttemptTerminal {
        attempt_id: ModelAttemptId,
        outcome: ModelAttemptOutcome,
    },
    RecordProviderTerminalDetail {
        attempt_id: ModelAttemptId,
        terminal: ProviderTerminal,
    },
    RecordProviderUsage {
        attempt_id: ModelAttemptId,
        usage: ProviderUsage,
    },
    RecordProviderDiagnostic {
        attempt_id: ModelAttemptId,
        diagnostic: ProviderDiagnostic,
    },
    RecordProviderResponseRejection {
        attempt_id: ModelAttemptId,
        rejection: ResponseRejection,
    },
    CommitAssistantItem {
        attempt_id: ModelAttemptId,
        item: CommittedAssistantItem,
    },
    RecordProviderBatch {
        attempt_id: ModelAttemptId,
        continuation_offer: Option<ProviderContinuationOffer>,
        observation: Option<ProviderOutputObservation>,
        assistant_items: Vec<CommittedAssistantItem>,
        proposals: Vec<ToolProposal>,
        usage: Vec<ProviderUsage>,
        diagnostics: Vec<ProviderDiagnostic>,
        terminal: ProviderTerminal,
    },
    RecordRejectedProviderBatch {
        attempt_id: ModelAttemptId,
        usage: Vec<ProviderUsage>,
        diagnostics: Vec<ProviderDiagnostic>,
        terminal: ProviderTerminal,
        rejection: ResponseRejection,
    },
    RecordToolProposal {
        attempt_id: ModelAttemptId,
        proposal: ToolProposal,
    },
    RecordToolIntentBatch {
        attempt_id: ModelAttemptId,
        intents: Vec<ToolIntent>,
    },
    RecordToolIntent {
        attempt_id: ModelAttemptId,
        intent: ToolIntent,
    },
    RecordHookIntentBatch {
        attempt_id: ModelAttemptId,
        intents: Vec<ToolIntent>,
    },
    RecordHookIntent {
        attempt_id: ModelAttemptId,
        intent: ToolIntent,
    },
    CommitToolProposalRejection {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        message: String,
    },
    ResolveToolAuthorization {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        decision: AuthorizationDecision,
    },
    RequestToolApprovalWithRules {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        approval_id: ApprovalId,
        request_rules: std::sync::Arc<[RequestRuleDigest]>,
    },
    RequestToolApproval {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        approval_id: ApprovalId,
    },
    ResolveToolApproval {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
        rejection_note: Option<String>,
    },
    PrepareToolEffect {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
    },
    StartToolEffect {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
    },
    RecordToolEffectOutcome {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
        outcome: EffectOutcome,
        result: Option<ToolResult>,
    },
    RecordUserInteractionResponse {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
        result: ToolResult,
    },
    /// Return an approved edit for reconsideration before preparing its filesystem mutation.
    RejectStaleManagedEdit {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
    },
    CommitToolOutcome {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
    },
    PrepareWorkspaceMutation {
        record: Box<ManagedMutationRecordV1>,
    },
    RecordWorkspaceMutationApplied {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
    },
    FinalizeWorkspaceMutation {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
    },
    RecordWorkspaceMutationConflict {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
        reason: ManagedMutationConflictReason,
    },
    RequireWorkspaceMutationRecovery {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
        reason: ManagedMutationRecoveryReason,
    },
    BeginTurnCommit,
    CommitTurn,
    RequestTurnInterrupt,
    InterruptTurn,
    FailTurn {
        reason: Option<TurnFailureReason>,
    },
    RequireRecovery,
    CompactContext {
        summary: ContextSummary,
    },
    RecordFailedContextCompaction {
        attempt_id: ModelAttemptId,
        models: Option<ProviderRequestModels>,
        rejection: ContextCompactionRejection,
        usage: Vec<ProviderUsage>,
        elapsed_millis: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReducerEvent {
    TurnStarted {
        turn_id: TurnId,
    },
    TurnInputAccepted {
        turn_id: TurnId,
    },
    ReviewStarted {
        review: ReviewStartedPayload,
    },
    ReviewOutcomeCommitted {
        review: ReviewOutcomeCommittedPayload,
    },
    LocalShellStarted {
        shell: LocalShellStartedPayload,
    },
    LocalShellOutcomeCommitted {
        shell: LocalShellOutcomeCommittedPayload,
    },
    ModelAttemptStarted {
        attempt_id: ModelAttemptId,
    },
    ProviderContinuationSelected {
        attempt_id: ModelAttemptId,
        checkpoint_attempt_id: ModelAttemptId,
    },
    ProviderContinuationOffered {
        attempt_id: ModelAttemptId,
        offer: ProviderContinuationOffer,
    },
    ProviderRetryScheduled {
        attempt_id: ModelAttemptId,
        retry_at_unix_ms: u64,
    },
    ProviderDispatchNotStartedRecorded {
        attempt_id: ModelAttemptId,
        dispatch_not_started: ProviderDispatchNotStarted,
    },
    ProviderTransportEnded {
        attempt_id: ModelAttemptId,
    },
    ModelAttemptTerminalRecorded {
        attempt_id: ModelAttemptId,
        outcome: ModelAttemptOutcome,
    },
    ProviderTerminalDetailRecorded {
        attempt_id: ModelAttemptId,
        terminal: ProviderTerminal,
    },
    ProviderUsageRecorded {
        attempt_id: ModelAttemptId,
        usage: ProviderUsage,
    },
    ProviderDiagnosticRecorded {
        attempt_id: ModelAttemptId,
        diagnostic: ProviderDiagnostic,
    },
    ProviderResponseRejectionRecorded {
        attempt_id: ModelAttemptId,
        rejection: ResponseRejection,
    },
    ProviderOutputObserved {
        attempt_id: ModelAttemptId,
        observation: ProviderOutputObservation,
    },
    AssistantItemCommitted {
        attempt_id: ModelAttemptId,
        item: CommittedAssistantItem,
    },
    ToolProposalRecorded {
        attempt_id: ModelAttemptId,
        proposal: ToolProposal,
    },
    ToolIntentRecorded {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent: ToolIntent,
    },
    HookIntentRecorded {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent: ToolIntent,
    },
    ToolProposalRejected {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        message: String,
    },
    ToolAuthorizationResolved {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        decision: AuthorizationDecision,
    },
    ToolApprovalRequested {
        request_rules: Option<std::sync::Arc<[RequestRuleDigest]>>,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        approval_id: ApprovalId,
    },
    ToolApprovalResolved {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
        rejection_note: Option<String>,
    },
    ToolEffectPrepared {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
    },
    ToolEffectExecutionStarted {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
    },
    ToolEffectOutcomeRecorded {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
        outcome: EffectOutcome,
        result: Option<ToolResult>,
    },
    ToolOutcomeCommitted {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        outcome: CanonicalToolOutcome,
    },
    WorkspaceMutationPrepared {
        record: Box<ManagedMutationRecordV1>,
    },
    WorkspaceMutationApplied {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
    },
    WorkspaceMutationFinalized {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
    },
    WorkspaceMutationConflictRecorded {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
        reason: ManagedMutationConflictReason,
    },
    WorkspaceMutationRecoveryRequired {
        mutation_id: codepursuit_protocol::WorkspaceMutationId,
        reason: ManagedMutationRecoveryReason,
    },
    TurnCommitStarted,
    TurnCommitted,
    TurnInterruptRequested,
    TurnInterrupted,
    TurnFailed {
        reason: Option<TurnFailureReason>,
    },
    RecoveryRequired,
    ContextCompacted {
        summary: ContextSummary,
    },
    FailedContextCompactionRecorded {
        attempt_id: ModelAttemptId,
        models: Option<ProviderRequestModels>,
        rejection: ContextCompactionRejection,
        usage: Vec<ProviderUsage>,
        elapsed_millis: Option<u64>,
    },
}

impl ReducerEvent {
    pub fn durable_event(&self) -> Option<DurableEvent> {
        match self {
            Self::TurnStarted { .. } => Some(DurableEvent::TurnStarted(TurnStartedPayload {})),
            Self::ReviewStarted { review } => Some(DurableEvent::ReviewStarted(review.clone())),
            Self::ReviewOutcomeCommitted { review } => {
                Some(DurableEvent::ReviewOutcomeCommitted(review.clone()))
            }
            Self::LocalShellStarted { shell } => {
                Some(DurableEvent::LocalShellStarted(shell.clone()))
            }
            Self::LocalShellOutcomeCommitted { shell } => {
                Some(DurableEvent::LocalShellOutcomeCommitted(shell.clone()))
            }
            Self::ModelAttemptStarted { attempt_id } => Some(DurableEvent::ModelAttemptStarted(
                ModelAttemptStartedPayload {
                    attempt_id: attempt_id.clone(),
                },
            )),
            Self::ProviderRetryScheduled { .. }
            | Self::ProviderContinuationSelected { .. }
            | Self::ProviderContinuationOffered { .. }
            | Self::ProviderDispatchNotStartedRecorded { .. }
            | Self::ProviderTransportEnded { .. }
            | Self::ModelAttemptTerminalRecorded { .. }
            | Self::ProviderTerminalDetailRecorded { .. }
            | Self::ProviderUsageRecorded { .. }
            | Self::ProviderDiagnosticRecorded { .. }
            | Self::ProviderResponseRejectionRecorded { .. }
            | Self::ProviderOutputObserved { .. }
            | Self::FailedContextCompactionRecorded { .. }
            | Self::TurnInterruptRequested
            | Self::WorkspaceMutationConflictRecorded { .. }
            | Self::WorkspaceMutationRecoveryRequired { .. }
            | Self::TurnInputAccepted { .. } => None,
            Self::AssistantItemCommitted { attempt_id, item } => Some(
                DurableEvent::AssistantItemCommitted(AssistantItemCommittedPayload {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.assistant_item_id().clone(),
                }),
            ),
            Self::ToolProposalRecorded {
                attempt_id,
                proposal,
            } => Some(DurableEvent::ToolProposalRecorded(
                ToolProposalRecordedPayload {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: proposal.tool_call_id().clone(),
                },
            )),
            Self::ToolIntentRecorded { .. }
            | Self::HookIntentRecorded { .. }
            | Self::ToolAuthorizationResolved { .. } => None,
            Self::ToolApprovalRequested {
                attempt_id,
                tool_call_id,
                approval_id,
                ..
            } => Some(DurableEvent::ApprovalRequested(ApprovalRequestedPayload {
                approval_id: approval_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
            })),
            Self::ToolApprovalResolved {
                attempt_id,
                tool_call_id,
                approval_id,
                decision,
                rejection_note,
                ..
            } => Some(DurableEvent::ApprovalResolved(ApprovalResolvedPayload {
                approval_id: approval_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                decision: *decision,
                rejection_note: rejection_note.clone(),
            })),
            Self::ToolEffectPrepared {
                attempt_id,
                tool_call_id,
                effect_id,
                ..
            } => Some(DurableEvent::EffectPrepared(EffectPreparedPayload {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                effect_id: effect_id.clone(),
            })),
            Self::ToolEffectExecutionStarted {
                attempt_id,
                tool_call_id,
                effect_id,
                ..
            } => Some(DurableEvent::EffectExecutionStarted(
                EffectExecutionStartedPayload {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    effect_id: effect_id.clone(),
                },
            )),
            Self::ToolEffectOutcomeRecorded {
                attempt_id,
                tool_call_id,
                effect_id,
                outcome,
                result,
                ..
            } => Some(DurableEvent::EffectOutcomeRecorded(
                EffectOutcomeRecordedPayload {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    effect_id: effect_id.clone(),
                    outcome: *outcome,
                    result: result.clone(),
                },
            )),
            Self::ToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } => Some(DurableEvent::ToolOutcomeCommitted(
                ToolOutcomeCommittedPayload {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    outcome: outcome.clone(),
                },
            )),
            Self::ToolProposalRejected {
                attempt_id,
                tool_call_id,
                message,
                ..
            } => Some(DurableEvent::ToolOutcomeCommitted(
                ToolOutcomeCommittedPayload {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                        reason: ToolNotExecutedReason::ProposalRejected {
                            message: message.clone(),
                        },
                    }),
                },
            )),
            Self::WorkspaceMutationPrepared { record } => Some(
                DurableEvent::WorkspaceMutationPrepared(WorkspaceMutationPreparedPayload {
                    mutation_id: record.mutation_id().clone(),
                    effect_id: record.tool_intent().effect_id().clone(),
                }),
            ),
            Self::WorkspaceMutationApplied { mutation_id } => Some(
                DurableEvent::WorkspaceMutationApplied(WorkspaceMutationAppliedPayload {
                    mutation_id: mutation_id.clone(),
                }),
            ),
            Self::WorkspaceMutationFinalized { mutation_id } => Some(
                DurableEvent::WorkspaceMutationFinalized(WorkspaceMutationFinalizedPayload {
                    mutation_id: mutation_id.clone(),
                }),
            ),
            Self::TurnCommitStarted => {
                Some(DurableEvent::TurnCommitStarted(TurnCommitStartedPayload {}))
            }
            Self::TurnCommitted => Some(DurableEvent::TurnCommitted(TurnCommittedPayload {})),
            Self::TurnInterrupted => Some(DurableEvent::TurnInterrupted(TurnInterruptedPayload {})),
            Self::TurnFailed { reason } => Some(DurableEvent::TurnFailed(TurnFailedPayload {
                reason: *reason,
            })),
            Self::RecoveryRequired => {
                Some(DurableEvent::RecoveryRequired(RecoveryRequiredPayload {}))
            }
            Self::ContextCompacted { summary } => {
                Some(DurableEvent::ContextCompacted(ContextCompactedPayload {
                    context_epoch: summary.context_epoch(),
                }))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reduction {
    state: SessionState,
    events: Vec<ReducerEvent>,
}

impl Reduction {
    pub fn state(&self) -> &SessionState {
        &self.state
    }

    pub fn events(&self) -> &[ReducerEvent] {
        &self.events
    }

    pub fn into_state(self) -> SessionState {
        self.state
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReducerError {
    RevisionConflict {
        expected: Revision,
        actual: Revision,
    },
    RevisionExhausted,
    NoActiveTurn,
    TurnInputMismatch,
    TurnAlreadyActive,
    TurnAlreadyTerminal,
    TurnRequiresRecovery,
    CommitBarrierCrossed,
    InterruptInProgress,
    InterruptNotRequested,
    InterruptNotSettled,
    NoActiveModelAttempt,
    AttemptNotActive {
        requested: ModelAttemptId,
        active: ModelAttemptId,
    },
    PreviousAttemptStillOpen,
    DuplicateTurnId,
    DuplicateAttemptId,
    ProviderTransportAlreadyEnded,
    ModelAttemptAlreadyTerminal,
    ProviderTerminalDetailAlreadyRecorded,
    ProviderTerminalDetailMismatch,
    ProviderDispatchNotStartedMismatch,
    ProviderRetryUnavailable,
    ProviderRetryAlreadyScheduled,
    ProviderRetryBeforeNotBefore,
    InvalidProviderContinuationOffer,
    InvalidProviderContinuationSelection,
    ProviderUsageLimitExceeded,
    ProviderUsageAfterFinal,
    ProviderDiagnosticLimitExceeded,
    AttemptClosedForItems,
    AssistantItemAlreadyCommitted,
    ProviderBatchAcceptanceRequired,
    ProviderBatchAcceptanceForbidden,
    ProviderBatchUnsafeDiagnostic,
    InvalidProviderOutputObservation,
    InvalidProviderResponseRejection,
    DuplicateToolProposal,
    ToolCallNotFound,
    ToolIntentBatchEmpty,
    ToolIntentBatchMismatch,
    ToolIntentAlreadyRecorded,
    ToolIntentMissing,
    IntentDigestMismatch,
    HookIntentNotLocal,
    HookIntentAttemptNotSettled,
    HookIntentIdCollision,
    ToolAuthorizationAlreadyResolved,
    ToolAuthorizationMissing,
    ToolAuthorizationDenied,
    ToolApprovalAlreadyRequested,
    ToolApprovalMissing,
    ApprovalIdMismatch,
    InvalidApprovalRejectionNote,
    ToolApprovalAlreadyResolved,
    ToolApprovalNotGranted,
    EffectIdMismatch,
    EffectOrderMismatch,
    EffectPhaseMismatch,
    UserInteractionMismatch,
    ToolOutcomeAlreadyCommitted,
    ToolOutcomeNotReady,
    ManagedMutationAlreadyPrepared,
    ManagedMutationEffectAlreadyBound,
    ManagedMutationTargetBusy,
    ManagedMutationIdentityMismatch,
    ManagedMutationIntentNotCanonical,
    ManagedMutationIntentArgumentsMismatch,
    ManagedMutationEffectNotPrepared,
    ManagedMutationNotPrepared,
    ManagedMutationNotApplied,
    ManagedMutationNotFinalized,
    ManagedMutationAlreadySettled,
    ManagedMutationSettlementMismatch,
    AttemptNotReadyForCommit,
    UnresolvedOutcomeUnknown,
    UnresolvedEffectOutcomeUnknown,
    UnresolvedToolProposal,
    TurnCommitNotStarted,
    ContextCompactionNotStable,
    ContextEpochMismatch,
    ContextCoverageNotAdvancing,
    ReplayEventMismatch,
    ReviewLifecycleMismatch,
    LocalShellLifecycleMismatch,
}

impl fmt::Display for ReducerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RevisionConflict { expected, actual } => write!(
                formatter,
                "revision conflict: expected {}, current revision is {}",
                expected.0, actual.0
            ),
            Self::RevisionExhausted => write!(formatter, "session revision is exhausted"),
            Self::NoActiveTurn => write!(formatter, "no active turn"),
            Self::TurnInputMismatch => {
                write!(formatter, "turn input does not match the active turn")
            }
            Self::TurnAlreadyActive => write!(formatter, "a turn is already active"),
            Self::TurnAlreadyTerminal => write!(formatter, "the current turn is terminal"),
            Self::TurnRequiresRecovery => {
                write!(formatter, "the current turn still requires recovery")
            }
            Self::CommitBarrierCrossed => {
                write!(formatter, "the turn commit barrier has been crossed")
            }
            Self::InterruptInProgress => {
                write!(formatter, "the turn is stopping and rejects new scheduling")
            }
            Self::InterruptNotRequested => write!(formatter, "turn interrupt was not requested"),
            Self::InterruptNotSettled => {
                write!(
                    formatter,
                    "turn interrupt still has unsettled external work"
                )
            }
            Self::NoActiveModelAttempt => write!(formatter, "no active model attempt"),
            Self::AttemptNotActive { requested, active } => write!(
                formatter,
                "model attempt {} is not active; active attempt is {}",
                requested.as_str(),
                active.as_str()
            ),
            Self::PreviousAttemptStillOpen => {
                write!(formatter, "the previous model attempt is still open")
            }
            Self::DuplicateTurnId => write!(formatter, "turn ID already exists"),
            Self::DuplicateAttemptId => write!(formatter, "model attempt ID already exists"),
            Self::ProviderTransportAlreadyEnded => {
                write!(formatter, "provider transport already ended")
            }
            Self::ModelAttemptAlreadyTerminal => {
                write!(formatter, "model attempt terminal outcome already recorded")
            }
            Self::ProviderTerminalDetailAlreadyRecorded => {
                write!(formatter, "Provider terminal detail already recorded")
            }
            Self::ProviderTerminalDetailMismatch => {
                write!(
                    formatter,
                    "Provider terminal detail does not match the attempt outcome"
                )
            }
            Self::ProviderDispatchNotStartedMismatch => write!(
                formatter,
                "Provider dispatch-not-started fact does not match the open attempt"
            ),
            Self::ProviderRetryUnavailable => {
                write!(
                    formatter,
                    "Provider retry is not available for this attempt"
                )
            }
            Self::ProviderRetryAlreadyScheduled => {
                write!(
                    formatter,
                    "this Turn has already scheduled its Provider retry"
                )
            }
            Self::ProviderRetryBeforeNotBefore => {
                write!(
                    formatter,
                    "Provider retry is scheduled before the advised time"
                )
            }
            Self::InvalidProviderContinuationOffer => write!(
                formatter,
                "Provider continuation offer does not match the completed hop"
            ),
            Self::InvalidProviderContinuationSelection => write!(
                formatter,
                "Provider continuation selection does not match the active Turn"
            ),
            Self::ProviderUsageLimitExceeded => {
                write!(formatter, "Provider usage observation limit exceeded")
            }
            Self::ProviderUsageAfterFinal => {
                write!(
                    formatter,
                    "Provider usage cannot follow provider-final usage"
                )
            }
            Self::ProviderDiagnosticLimitExceeded => {
                write!(formatter, "Provider diagnostic observation limit exceeded")
            }
            Self::AttemptClosedForItems => {
                write!(formatter, "model attempt no longer accepts finalized items")
            }
            Self::AssistantItemAlreadyCommitted => {
                write!(
                    formatter,
                    "the model attempt already has this final assistant item"
                )
            }
            Self::ProviderBatchAcceptanceRequired => write!(
                formatter,
                "a completed Provider batch must atomically accept at least one item"
            ),
            Self::ProviderBatchAcceptanceForbidden => write!(
                formatter,
                "a non-success Provider batch cannot contain accepted items"
            ),
            Self::ProviderBatchUnsafeDiagnostic => write!(
                formatter,
                "a completed Provider batch cannot contain a rejected-unsafe diagnostic"
            ),
            Self::InvalidProviderOutputObservation => write!(
                formatter,
                "Provider output observation does not match a safe non-completed attempt"
            ),
            Self::InvalidProviderResponseRejection => {
                write!(
                    formatter,
                    "Provider response rejection does not match the open attempt"
                )
            }
            Self::DuplicateToolProposal => write!(formatter, "tool call ID already recorded"),
            Self::ToolCallNotFound => write!(formatter, "tool call was not durably proposed"),
            Self::ToolIntentBatchEmpty => write!(formatter, "ToolIntent batch must not be empty"),
            Self::ToolIntentBatchMismatch => write!(
                formatter,
                "ToolIntent batch does not exactly cover pending durable proposals"
            ),
            Self::ToolIntentAlreadyRecorded => write!(formatter, "ToolIntent already recorded"),
            Self::ToolIntentMissing => write!(formatter, "ToolIntent has not been recorded"),
            Self::IntentDigestMismatch => write!(formatter, "ToolIntent digest does not match"),
            Self::HookIntentNotLocal => {
                write!(
                    formatter,
                    "after-edit intent must use the local Hook principal"
                )
            }
            Self::HookIntentAttemptNotSettled => write!(
                formatter,
                "after-edit Hook intents require a completed Provider attempt with settled original Tools"
            ),
            Self::HookIntentIdCollision => {
                write!(
                    formatter,
                    "after-edit Hook intent Tool call ID already exists"
                )
            }
            Self::ToolAuthorizationAlreadyResolved => {
                write!(formatter, "Tool authorization already resolved")
            }
            Self::ToolAuthorizationMissing => {
                write!(formatter, "Tool authorization has not been resolved")
            }
            Self::ToolAuthorizationDenied => write!(formatter, "Tool authorization was denied"),
            Self::ToolApprovalAlreadyRequested => {
                write!(formatter, "Tool approval already requested")
            }
            Self::ToolApprovalMissing => write!(formatter, "Tool approval was not requested"),
            Self::ApprovalIdMismatch => write!(formatter, "approval ID does not match"),
            Self::InvalidApprovalRejectionNote => write!(
                formatter,
                "approval rejection note must be nonblank, at most {MAX_CONTEXT_FRAGMENT_BYTES} bytes, and attached only to a denial"
            ),
            Self::ToolApprovalAlreadyResolved => {
                write!(formatter, "Tool approval already resolved")
            }
            Self::ToolApprovalNotGranted => write!(formatter, "Tool approval was not granted"),
            Self::EffectIdMismatch => write!(formatter, "effect ID does not match ToolIntent"),
            Self::EffectOrderMismatch => {
                write!(
                    formatter,
                    "effect does not follow ToolIntent declaration order"
                )
            }
            Self::EffectPhaseMismatch => write!(formatter, "effect is in the wrong phase"),
            Self::UserInteractionMismatch => {
                write!(
                    formatter,
                    "response does not match a pending user interaction"
                )
            }
            Self::ToolOutcomeAlreadyCommitted => write!(formatter, "ToolOutcome already committed"),
            Self::ToolOutcomeNotReady => write!(formatter, "ToolOutcome is not ready to commit"),
            Self::ManagedMutationAlreadyPrepared => {
                write!(formatter, "managed mutation ID is already prepared")
            }
            Self::ManagedMutationEffectAlreadyBound => {
                write!(formatter, "managed mutation effect is already bound")
            }
            Self::ManagedMutationTargetBusy => {
                write!(
                    formatter,
                    "Workspace target already has an unsettled managed mutation"
                )
            }
            Self::ManagedMutationIdentityMismatch => {
                write!(
                    formatter,
                    "managed mutation identity does not match active durable state"
                )
            }
            Self::ManagedMutationIntentNotCanonical => {
                write!(
                    formatter,
                    "managed mutation ToolIntent digest is not canonical v1"
                )
            }
            Self::ManagedMutationIntentArgumentsMismatch => {
                write!(
                    formatter,
                    "managed mutation does not match ToolIntent arguments"
                )
            }
            Self::ManagedMutationEffectNotPrepared => {
                write!(formatter, "managed mutation effect is not durably prepared")
            }
            Self::ManagedMutationNotPrepared => {
                write!(formatter, "managed mutation is not in Prepared phase")
            }
            Self::ManagedMutationNotApplied => {
                write!(formatter, "managed mutation is not in Applied phase")
            }
            Self::ManagedMutationNotFinalized => {
                write!(formatter, "managed mutation is not durably Finalized")
            }
            Self::ManagedMutationAlreadySettled => {
                write!(
                    formatter,
                    "managed mutation already has a terminal settlement"
                )
            }
            Self::ManagedMutationSettlementMismatch => {
                write!(
                    formatter,
                    "managed mutation settlement does not match effect outcome"
                )
            }
            Self::AttemptNotReadyForCommit => {
                write!(formatter, "model attempt is not ready for turn commit")
            }
            Self::UnresolvedOutcomeUnknown => {
                write!(
                    formatter,
                    "an earlier model attempt has an unresolved unknown outcome"
                )
            }
            Self::UnresolvedEffectOutcomeUnknown => {
                write!(formatter, "a Tool effect has an unresolved unknown outcome")
            }
            Self::UnresolvedToolProposal => {
                write!(formatter, "a model attempt has an unresolved tool proposal")
            }
            Self::TurnCommitNotStarted => write!(formatter, "turn commit has not started"),
            Self::ContextCompactionNotStable => {
                write!(
                    formatter,
                    "context requires a terminal turn or a settled active Tool cycle"
                )
            }
            Self::ContextEpochMismatch => {
                write!(
                    formatter,
                    "context compaction must advance the epoch by one"
                )
            }
            Self::ContextCoverageNotAdvancing => {
                write!(formatter, "context compaction must advance ledger coverage")
            }
            Self::ReplayEventMismatch => {
                write!(
                    formatter,
                    "recorded event does not match the reachable transition"
                )
            }
            Self::ReviewLifecycleMismatch => {
                write!(
                    formatter,
                    "local review lifecycle does not match the active review"
                )
            }
            Self::LocalShellLifecycleMismatch => {
                write!(
                    formatter,
                    "local shell lifecycle does not match the active shell Turn"
                )
            }
        }
    }
}

impl Error for ReducerError {}

pub fn reduce(state: &SessionState, command: ReducerCommand) -> Result<Reduction, ReducerError> {
    if command.expected_revision != state.revision {
        return Err(ReducerError::RevisionConflict {
            expected: command.expected_revision,
            actual: state.revision,
        });
    }
    if state.revision.0 == u64::MAX {
        return Err(ReducerError::RevisionExhausted);
    }

    if let ReducerAction::RecordProviderDispatchNotStartedAndFail {
        attempt_id,
        dispatch_not_started,
    } = &command.action
    {
        let mut next = state.clone();
        let fact = decide_provider_dispatch_not_started(&next, attempt_id, dispatch_not_started)?;
        evolve(&mut next, &fact);
        let failed = decide(&next, &ReducerAction::FailTurn { reason: None })?;
        evolve(&mut next, &failed);
        next.revision = Revision(state.revision.0 + 1);
        return Ok(Reduction {
            state: next,
            events: vec![fact, failed],
        });
    }

    if let ReducerAction::AcceptTurnInputAndStartModelAttempt {
        turn_id,
        attempt_id,
    } = &command.action
    {
        let mut next = state.clone();
        let accepted = decide_turn_input(&next, turn_id)?;
        evolve(&mut next, &accepted);
        let started = decide(
            &next,
            &ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        )?;
        evolve(&mut next, &started);
        next.revision = Revision(state.revision.0 + 1);
        return Ok(Reduction {
            state: next,
            events: vec![accepted, started],
        });
    }

    if let ReducerAction::StartNativeContinuation {
        attempt_id,
        checkpoint_attempt_id,
    } = &command.action
    {
        let mut next = state.clone();
        let started = decide(
            &next,
            &ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        )?;
        evolve(&mut next, &started);
        let selected =
            decide_provider_continuation_selection(&next, attempt_id, checkpoint_attempt_id)?;
        evolve(&mut next, &selected);
        next.revision = Revision(state.revision.0 + 1);
        return Ok(Reduction {
            state: next,
            events: vec![started, selected],
        });
    }

    let mut pending_observation = None;
    let mut pending_continuation_offer = None;
    let actions = match command.action {
        ReducerAction::RecordProviderBatch {
            attempt_id,
            continuation_offer,
            observation,
            assistant_items,
            proposals,
            usage,
            diagnostics,
            terminal,
        } => {
            let outcome = terminal.outcome();
            let has_acceptance = !assistant_items.is_empty() || !proposals.is_empty();
            if outcome == ModelAttemptOutcome::Completed && !has_acceptance {
                return Err(ReducerError::ProviderBatchAcceptanceRequired);
            }
            if outcome != ModelAttemptOutcome::Completed && has_acceptance {
                return Err(ReducerError::ProviderBatchAcceptanceForbidden);
            }
            if continuation_offer.is_some()
                && usage.last().is_none_or(|usage| {
                    usage.finality() != UsageFinality::Final
                        || usage.output_tokens().is_none_or(|output| output == 0)
                })
            {
                return Err(ReducerError::InvalidProviderContinuationOffer);
            }
            if observation.is_some()
                && (outcome == ModelAttemptOutcome::Completed
                    || diagnostics.iter().any(|diagnostic| {
                        diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
                    }))
            {
                return Err(ReducerError::InvalidProviderOutputObservation);
            }
            if outcome == ModelAttemptOutcome::Completed
                && diagnostics.iter().any(|diagnostic| {
                    diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
                })
            {
                return Err(ReducerError::ProviderBatchUnsafeDiagnostic);
            }
            pending_observation = observation.map(|observation| (attempt_id.clone(), observation));
            pending_continuation_offer =
                continuation_offer.map(|offer| (attempt_id.clone(), offer));
            let mut actions = Vec::with_capacity(
                assistant_items
                    .len()
                    .saturating_add(proposals.len())
                    .saturating_add(usage.len())
                    .saturating_add(diagnostics.len())
                    .saturating_add(3),
            );
            actions.extend(assistant_items.into_iter().map(|item| {
                ReducerAction::CommitAssistantItem {
                    attempt_id: attempt_id.clone(),
                    item,
                }
            }));
            actions.extend(proposals.into_iter().map(|proposal| {
                ReducerAction::RecordToolProposal {
                    attempt_id: attempt_id.clone(),
                    proposal,
                }
            }));
            actions.extend(
                usage
                    .into_iter()
                    .map(|usage| ReducerAction::RecordProviderUsage {
                        attempt_id: attempt_id.clone(),
                        usage,
                    }),
            );
            actions.extend(diagnostics.into_iter().map(|diagnostic| {
                ReducerAction::RecordProviderDiagnostic {
                    attempt_id: attempt_id.clone(),
                    diagnostic,
                }
            }));
            actions.push(ReducerAction::RecordProviderTerminalDetail {
                attempt_id: attempt_id.clone(),
                terminal,
            });
            actions.push(ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            });
            actions.push(ReducerAction::RecordModelAttemptTerminal {
                attempt_id,
                outcome,
            });
            actions
        }
        ReducerAction::RecordRejectedProviderBatch {
            attempt_id,
            usage,
            diagnostics,
            terminal,
            rejection,
        } => {
            if terminal.outcome() != ModelAttemptOutcome::Completed {
                return Err(ReducerError::ProviderTerminalDetailMismatch);
            }
            if diagnostics.iter().any(|diagnostic| {
                diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
            }) {
                return Err(ReducerError::ProviderBatchUnsafeDiagnostic);
            }
            let interrupting = state
                .current_turn
                .as_ref()
                .is_some_and(|turn| turn.lifecycle == TurnLifecycle::Interrupting);
            let mut actions = Vec::with_capacity(
                usage
                    .len()
                    .saturating_add(diagnostics.len())
                    .saturating_add(5),
            );
            actions.push(ReducerAction::RecordProviderResponseRejection {
                attempt_id: attempt_id.clone(),
                rejection,
            });
            actions.extend(
                usage
                    .into_iter()
                    .map(|usage| ReducerAction::RecordProviderUsage {
                        attempt_id: attempt_id.clone(),
                        usage,
                    }),
            );
            actions.extend(diagnostics.into_iter().map(|diagnostic| {
                ReducerAction::RecordProviderDiagnostic {
                    attempt_id: attempt_id.clone(),
                    diagnostic,
                }
            }));
            actions.push(ReducerAction::RecordProviderTerminalDetail {
                attempt_id: attempt_id.clone(),
                terminal,
            });
            actions.push(ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            });
            actions.push(ReducerAction::RecordModelAttemptTerminal {
                attempt_id,
                outcome: ModelAttemptOutcome::Completed,
            });
            actions.push(if interrupting {
                ReducerAction::InterruptTurn
            } else {
                ReducerAction::FailTurn { reason: None }
            });
            actions
        }
        ReducerAction::RecordToolIntentBatch {
            attempt_id,
            intents,
        } => {
            if intents.is_empty() {
                return Err(ReducerError::ToolIntentBatchEmpty);
            }
            let attempt = state
                .current_turn
                .as_ref()
                .ok_or(ReducerError::NoActiveTurn)
                .and_then(|turn| active_attempt(turn, &attempt_id))?;
            if !attempt.is_closed() || attempt.outcome != Some(ModelAttemptOutcome::Completed) {
                return Err(ReducerError::ToolIntentBatchMismatch);
            }
            let pending_ids: Vec<&ToolCallId> = attempt
                .tool_calls
                .iter()
                .filter(|tool_call| {
                    tool_call.intent.is_none() && tool_call.committed_outcome.is_none()
                })
                .map(ToolCallState::tool_call_id)
                .collect();
            if pending_ids.len() != intents.len()
                || pending_ids
                    .iter()
                    .zip(&intents)
                    .any(|(expected, intent)| *expected != intent.tool_call_id())
            {
                return Err(ReducerError::ToolIntentBatchMismatch);
            }
            intents
                .into_iter()
                .map(|intent| ReducerAction::RecordToolIntent {
                    attempt_id: attempt_id.clone(),
                    intent,
                })
                .collect()
        }
        ReducerAction::RecordHookIntentBatch {
            attempt_id,
            intents,
        } => {
            if intents.is_empty() {
                return Err(ReducerError::ToolIntentBatchEmpty);
            }
            intents
                .into_iter()
                .map(|intent| ReducerAction::RecordHookIntent {
                    attempt_id: attempt_id.clone(),
                    intent,
                })
                .collect()
        }
        ReducerAction::RecordUserInteractionResponse {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
            result,
        } => {
            let turn = state
                .current_turn
                .as_ref()
                .ok_or(ReducerError::NoActiveTurn)?;
            if turn.id() != &turn_id {
                return Err(ReducerError::UserInteractionMismatch);
            }
            let tool_call = active_tool_call(turn, &attempt_id, &tool_call_id)?;
            let intent = ensure_intent_digest(tool_call, &intent_digest)?;
            if !is_builtin_user_interaction_intent(intent)
                || tool_call.effect().is_none_or(|effect| {
                    effect.effect_id() != &effect_id || effect.phase() != ToolEffectPhase::Prepared
                })
            {
                return Err(ReducerError::UserInteractionMismatch);
            }
            vec![
                ReducerAction::StartToolEffect {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    intent_digest: intent_digest.clone(),
                    effect_id: effect_id.clone(),
                },
                ReducerAction::RecordToolEffectOutcome {
                    attempt_id,
                    tool_call_id,
                    intent_digest,
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: Some(result),
                },
            ]
        }
        ReducerAction::CompleteLocalShell { shell }
            if shell.outcome == EffectOutcome::OutcomeUnknown =>
        {
            vec![
                ReducerAction::CompleteLocalShell {
                    shell: shell.clone(),
                },
                ReducerAction::RequireRecovery,
            ]
        }
        action => vec![action],
    };

    let mut next = state.clone();
    let mut events = Vec::with_capacity(actions.len());
    for action in actions {
        let event = decide(&next, &action)?;
        evolve(&mut next, &event);
        let terminal_detail_recorded =
            matches!(event, ReducerEvent::ProviderTerminalDetailRecorded { .. });
        events.push(event);
        if terminal_detail_recorded
            && let Some((attempt_id, observation)) = pending_observation.take()
        {
            let event = decide_provider_output_observation(&next, &attempt_id, &observation)?;
            evolve(&mut next, &event);
            events.push(event);
        }
    }
    if let Some((attempt_id, offer)) = pending_continuation_offer {
        let event = decide_provider_continuation_offer(&next, &attempt_id, &offer)?;
        evolve(&mut next, &event);
        events.push(event);
    }
    next.revision = Revision(state.revision.0 + 1);
    Ok(Reduction {
        state: next,
        events,
    })
}

fn decide_provider_continuation_selection(
    state: &SessionState,
    attempt_id: &ModelAttemptId,
    checkpoint_attempt_id: &ModelAttemptId,
) -> Result<ReducerEvent, ReducerError> {
    let turn = state
        .current_turn
        .as_ref()
        .ok_or(ReducerError::NoActiveTurn)?;
    let attempt = active_attempt(turn, attempt_id)?;
    let previous = turn
        .attempts
        .iter()
        .rev()
        .nth(1)
        .ok_or(ReducerError::InvalidProviderContinuationSelection)?;
    let directly_follows_offer =
        &previous.id == checkpoint_attempt_id && previous.continuation_offer.is_some();
    let retries_selection = previous.outcome == Some(ModelAttemptOutcome::Failed)
        && previous.retry_at_unix_ms.is_some()
        && previous.selected_checkpoint_attempt_id.as_ref() == Some(checkpoint_attempt_id);
    if turn.lifecycle != TurnLifecycle::Active
        || attempt.is_closed()
        || attempt.transport_ended
        || attempt.outcome.is_some()
        || attempt.selected_checkpoint_attempt_id.is_some()
        || !(directly_follows_offer || retries_selection)
    {
        return Err(ReducerError::InvalidProviderContinuationSelection);
    }
    Ok(ReducerEvent::ProviderContinuationSelected {
        attempt_id: attempt_id.clone(),
        checkpoint_attempt_id: checkpoint_attempt_id.clone(),
    })
}

fn decide_provider_continuation_offer(
    state: &SessionState,
    attempt_id: &ModelAttemptId,
    offer: &ProviderContinuationOffer,
) -> Result<ReducerEvent, ReducerError> {
    let turn = state
        .current_turn
        .as_ref()
        .ok_or(ReducerError::NoActiveTurn)?;
    let attempt = active_attempt(turn, attempt_id)?;
    let origin_matches = matches!(
        (
            &attempt.selected_checkpoint_attempt_id,
            &offer.original_input,
        ),
        (None, Some(_)) | (Some(_), None)
    );
    if !matches!(
        turn.lifecycle,
        TurnLifecycle::Active | TurnLifecycle::Interrupting
    ) || !attempt.is_closed()
        || attempt.outcome != Some(ModelAttemptOutcome::Incomplete)
        || attempt
            .terminal_detail
            .as_ref()
            .is_none_or(|terminal| terminal.outcome() != ModelAttemptOutcome::Incomplete)
        || attempt.continuation_offer.is_some()
        || attempt.response_rejection.is_some()
        || !attempt.assistant_items.is_empty()
        || !attempt.tool_calls.is_empty()
        || attempt.diagnostics.iter().any(|diagnostic| {
            diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
        })
        || attempt.usage.last().is_none_or(|usage| {
            usage.finality() != UsageFinality::Final
                || usage.output_tokens().is_none_or(|output| output == 0)
        })
        || !origin_matches
    {
        return Err(ReducerError::InvalidProviderContinuationOffer);
    }
    Ok(ReducerEvent::ProviderContinuationOffered {
        attempt_id: attempt_id.clone(),
        offer: offer.clone(),
    })
}

fn decide_provider_output_observation(
    state: &SessionState,
    attempt_id: &ModelAttemptId,
    observation: &ProviderOutputObservation,
) -> Result<ReducerEvent, ReducerError> {
    let turn = state
        .current_turn
        .as_ref()
        .ok_or(ReducerError::NoActiveTurn)?;
    let attempt = active_attempt(turn, attempt_id)?;
    ensure_attempt_accepts_items(attempt)?;
    if !matches!(
        turn.lifecycle,
        TurnLifecycle::Active | TurnLifecycle::Interrupting
    ) || attempt.provider_output_observation.is_some()
        || attempt.response_rejection.is_some()
        || !attempt.assistant_items.is_empty()
        || !attempt.tool_calls.is_empty()
        || attempt.diagnostics.iter().any(|diagnostic| {
            diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
        })
        || attempt.terminal_detail.as_ref().is_none_or(|terminal| {
            terminal.outcome() == ModelAttemptOutcome::Completed
                || matches!(
                    terminal.cause(),
                    Some(crate::ProviderTerminalCause::NotDispatched)
                )
        })
        || crate::provider_output::observation_reference_text(
            turn.id(),
            attempt_id,
            &observation.metadata(),
        )
        .len()
            > MAX_CONTEXT_FRAGMENT_BYTES
        || !crate::provider_output::observation_sources_fit(
            state.session_id(),
            turn.id(),
            attempt_id,
            attempt
                .terminal_detail
                .as_ref()
                .expect("terminal checked above"),
            observation,
        )
    {
        return Err(ReducerError::InvalidProviderOutputObservation);
    }
    Ok(ReducerEvent::ProviderOutputObserved {
        attempt_id: attempt_id.clone(),
        observation: observation.clone(),
    })
}

fn decide_turn_input(state: &SessionState, turn_id: &TurnId) -> Result<ReducerEvent, ReducerError> {
    let turn = state
        .current_turn
        .as_ref()
        .ok_or(ReducerError::NoActiveTurn)?;
    if turn.id() != turn_id {
        return Err(ReducerError::TurnInputMismatch);
    }
    if turn.is_review() {
        return Err(ReducerError::ReviewLifecycleMismatch);
    }
    if turn.terminal().is_some() {
        return Err(ReducerError::TurnAlreadyTerminal);
    }
    if turn.lifecycle != TurnLifecycle::Active {
        return Err(ReducerError::InterruptInProgress);
    }
    Ok(ReducerEvent::TurnInputAccepted {
        turn_id: turn_id.clone(),
    })
}

impl ReducerAction {
    pub(crate) fn request_approval(
        attempt_id: &ModelAttemptId,
        tool_call_id: &ToolCallId,
        intent_digest: &IntentDigest,
        approval_id: &ApprovalId,
        request_rules: Option<std::sync::Arc<[RequestRuleDigest]>>,
    ) -> Self {
        if let Some(request_rules) = request_rules {
            Self::RequestToolApprovalWithRules {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                approval_id: approval_id.clone(),
                request_rules,
            }
        } else {
            Self::RequestToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                approval_id: approval_id.clone(),
            }
        }
    }
}

fn decide(state: &SessionState, action: &ReducerAction) -> Result<ReducerEvent, ReducerError> {
    if let ReducerAction::StartTurn { turn_id } = action {
        return match state.current_turn.as_ref() {
            Some(turn) if turn.terminal().is_none() => Err(ReducerError::TurnAlreadyActive),
            Some(turn) if turn.terminal() == Some(TurnTerminalState::RecoveryRequired) => {
                Err(ReducerError::TurnRequiresRecovery)
            }
            Some(_) | None if state.used_turn_ids.contains(turn_id) => {
                Err(ReducerError::DuplicateTurnId)
            }
            Some(_) | None => Ok(ReducerEvent::TurnStarted {
                turn_id: turn_id.clone(),
            }),
        };
    }

    if let ReducerAction::StartReview { review } = action {
        if let Some(turn) = state.current_turn.as_ref() {
            if turn.terminal().is_none() {
                return Err(ReducerError::TurnAlreadyActive);
            }
            if turn.terminal() == Some(TurnTerminalState::RecoveryRequired) {
                return Err(ReducerError::TurnRequiresRecovery);
            }
        }
        if state.used_turn_ids.contains(&review.turn_id) {
            return Err(ReducerError::DuplicateTurnId);
        }
        return Ok(ReducerEvent::ReviewStarted {
            review: review.clone(),
        });
    }

    if let ReducerAction::StartLocalShell { shell } = action {
        if let Some(turn) = state.current_turn.as_ref() {
            if turn.terminal().is_none() {
                return Err(ReducerError::TurnAlreadyActive);
            }
            if turn.terminal() == Some(TurnTerminalState::RecoveryRequired) {
                return Err(ReducerError::TurnRequiresRecovery);
            }
        }
        if state.used_turn_ids.contains(&shell.turn_id) {
            return Err(ReducerError::DuplicateTurnId);
        }
        return Ok(ReducerEvent::LocalShellStarted {
            shell: shell.clone(),
        });
    }

    if let ReducerAction::CompleteReview { review } = action {
        let turn = state
            .current_turn
            .as_ref()
            .ok_or(ReducerError::NoActiveTurn)?;
        if !turn.is_review() || turn.id() != &review.turn_id {
            return Err(ReducerError::ReviewLifecycleMismatch);
        }
        if turn.terminal().is_some() {
            return Err(ReducerError::TurnAlreadyTerminal);
        }
        return Ok(ReducerEvent::ReviewOutcomeCommitted {
            review: review.clone(),
        });
    }

    if let ReducerAction::CompleteLocalShell { shell } = action {
        let turn = state
            .current_turn
            .as_ref()
            .ok_or(ReducerError::NoActiveTurn)?;
        if turn.local_shell.is_none() || turn.id() != &shell.turn_id {
            return Err(ReducerError::LocalShellLifecycleMismatch);
        }
        if turn.terminal().is_some()
            || turn.lifecycle != TurnLifecycle::Active
            || turn
                .local_shell
                .as_ref()
                .is_some_and(|local_shell| local_shell.outcome.is_some())
        {
            return Err(ReducerError::TurnAlreadyTerminal);
        }
        return Ok(ReducerEvent::LocalShellOutcomeCommitted {
            shell: shell.clone(),
        });
    }

    if let ReducerAction::CompactContext { summary } = action {
        let stable = state.current_turn.as_ref().is_some_and(|turn| {
            turn.terminal().is_some()
                || (turn.lifecycle == TurnLifecycle::Active && turn.latest_tool_cycle_is_settled())
        });
        if !stable {
            return Err(ReducerError::ContextCompactionNotStable);
        }
        if summary.context_epoch().0 != state.context_epoch.0 + 1 {
            return Err(ReducerError::ContextEpochMismatch);
        }
        if summary.covered_ledger_entries() <= state.compacted_ledger_entries {
            return Err(ReducerError::ContextCoverageNotAdvancing);
        }
        return Ok(ReducerEvent::ContextCompacted {
            summary: summary.clone(),
        });
    }

    if let ReducerAction::RecordFailedContextCompaction {
        attempt_id,
        models,
        rejection,
        usage,
        elapsed_millis,
    } = action
    {
        let stable = state.current_turn.as_ref().is_some_and(|turn| {
            turn.terminal().is_some()
                || (turn.lifecycle == TurnLifecycle::Active && turn.latest_tool_cycle_is_settled())
        });
        if !stable {
            return Err(ReducerError::ContextCompactionNotStable);
        }
        return Ok(ReducerEvent::FailedContextCompactionRecorded {
            attempt_id: attempt_id.clone(),
            models: models.clone(),
            rejection: *rejection,
            usage: usage.clone(),
            elapsed_millis: *elapsed_millis,
        });
    }

    let turn = state
        .current_turn
        .as_ref()
        .ok_or(ReducerError::NoActiveTurn)?;
    if turn.is_review() {
        return Err(ReducerError::ReviewLifecycleMismatch);
    }
    if let Some(local_shell) = &turn.local_shell {
        let recovery_of_unknown = matches!(action, ReducerAction::RequireRecovery)
            && local_shell
                .outcome()
                .is_some_and(|outcome| outcome.outcome == EffectOutcome::OutcomeUnknown);
        if !recovery_of_unknown {
            return Err(ReducerError::LocalShellLifecycleMismatch);
        }
    }
    // Older sessions used RecoveryRequired for model-only failures as well. Append
    // their missing request facts and Failed terminal without rewriting history.
    let settling_request = turn.terminal() == Some(TurnTerminalState::RecoveryRequired)
        && matches!(
            action,
            ReducerAction::RecordProviderTerminalDetail { .. }
                | ReducerAction::RecordProviderTransportEnded { .. }
                | ReducerAction::RecordModelAttemptTerminal { .. }
                | ReducerAction::FailTurn { .. }
        )
        && state.has_stopped_provider_request();
    if turn.terminal().is_some() && !settling_request {
        return Err(ReducerError::TurnAlreadyTerminal);
    }
    if turn.lifecycle == TurnLifecycle::Committing
        && !matches!(
            action,
            ReducerAction::CommitTurn
                | ReducerAction::InterruptTurn
                | ReducerAction::FailTurn { .. }
                | ReducerAction::RequireRecovery
        )
    {
        return Err(ReducerError::CommitBarrierCrossed);
    }
    if turn.lifecycle == TurnLifecycle::Interrupting
        && !matches!(
            action,
            ReducerAction::RecordProviderTransportEnded { .. }
                | ReducerAction::RecordModelAttemptTerminal { .. }
                | ReducerAction::RecordProviderTerminalDetail { .. }
                | ReducerAction::RecordProviderUsage { .. }
                | ReducerAction::RecordProviderDiagnostic { .. }
                | ReducerAction::RecordProviderResponseRejection { .. }
                | ReducerAction::RecordToolEffectOutcome { .. }
                | ReducerAction::CommitToolOutcome { .. }
                | ReducerAction::CommitToolProposalRejection { .. }
                | ReducerAction::RecordWorkspaceMutationApplied { .. }
                | ReducerAction::FinalizeWorkspaceMutation { .. }
                | ReducerAction::RecordWorkspaceMutationConflict { .. }
                | ReducerAction::RequireWorkspaceMutationRecovery { .. }
                | ReducerAction::InterruptTurn
                | ReducerAction::FailTurn { .. }
                | ReducerAction::RequireRecovery
        )
    {
        return Err(ReducerError::InterruptInProgress);
    }

    match action {
        ReducerAction::StartTurn { .. }
        | ReducerAction::StartReview { .. }
        | ReducerAction::CompleteReview { .. }
        | ReducerAction::CompactContext { .. }
        | ReducerAction::RecordFailedContextCompaction { .. } => {
            unreachable!("session-level action was handled above")
        }
        ReducerAction::AcceptTurnInputAndStartModelAttempt { .. }
        | ReducerAction::StartNativeContinuation { .. } => {
            unreachable!("attempt-start actions were handled above")
        }
        ReducerAction::RecordProviderDispatchNotStartedAndFail { .. }
        | ReducerAction::RecordProviderBatch { .. }
        | ReducerAction::RecordRejectedProviderBatch { .. }
        | ReducerAction::RecordToolIntentBatch { .. }
        | ReducerAction::RecordHookIntentBatch { .. }
        | ReducerAction::RecordUserInteractionResponse { .. } => {
            unreachable!("domain batches are expanded before deciding individual events")
        }
        ReducerAction::StartModelAttempt { attempt_id } => {
            if state.used_attempt_ids.contains(attempt_id) {
                return Err(ReducerError::DuplicateAttemptId);
            }
            if turn
                .attempts
                .last()
                .is_some_and(|attempt| !attempt.is_closed())
            {
                return Err(ReducerError::PreviousAttemptStillOpen);
            }
            if turn
                .attempts
                .iter()
                .flat_map(|attempt| &attempt.tool_calls)
                .any(ToolCallState::has_unknown_effect_outcome)
            {
                return Err(ReducerError::UnresolvedEffectOutcomeUnknown);
            }
            if turn
                .attempts
                .iter()
                .any(|attempt| attempt.outcome == Some(ModelAttemptOutcome::OutcomeUnknown))
            {
                return Err(ReducerError::UnresolvedOutcomeUnknown);
            }
            if turn
                .attempts
                .iter()
                .flat_map(|attempt| &attempt.tool_calls)
                .any(|tool_call| tool_call.committed_outcome.is_none())
            {
                return Err(ReducerError::UnresolvedToolProposal);
            }
            Ok(ReducerEvent::ModelAttemptStarted {
                attempt_id: attempt_id.clone(),
            })
        }
        ReducerAction::ScheduleProviderRetry {
            attempt_id,
            retry_at_unix_ms,
        } => {
            if turn
                .attempts
                .iter()
                .any(|attempt| attempt.retry_at_unix_ms.is_some())
            {
                return Err(ReducerError::ProviderRetryAlreadyScheduled);
            }
            let advice = turn
                .retry_failure(attempt_id)
                .ok_or(ReducerError::ProviderRetryUnavailable)?;
            if advice
                .not_before_unix_ms()
                .is_some_and(|not_before| *retry_at_unix_ms < not_before)
            {
                return Err(ReducerError::ProviderRetryBeforeNotBefore);
            }
            Ok(ReducerEvent::ProviderRetryScheduled {
                attempt_id: attempt_id.clone(),
                retry_at_unix_ms: *retry_at_unix_ms,
            })
        }
        ReducerAction::RecordProviderTransportEnded { attempt_id } => {
            let attempt = active_attempt(turn, attempt_id)?;
            if attempt.dispatch_not_started.is_some() {
                return Err(ReducerError::ProviderDispatchNotStartedMismatch);
            }
            if attempt.transport_ended {
                return Err(ReducerError::ProviderTransportAlreadyEnded);
            }
            if matches!(
                attempt
                    .terminal_detail
                    .as_ref()
                    .and_then(ProviderTerminal::cause),
                Some(crate::ProviderTerminalCause::NotDispatched)
            ) {
                return Err(ReducerError::ProviderTerminalDetailMismatch);
            }
            Ok(ReducerEvent::ProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            })
        }
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id,
            outcome,
        } => {
            let attempt = active_attempt(turn, attempt_id)?;
            if attempt.dispatch_not_started.is_some() {
                return Err(ReducerError::ProviderDispatchNotStartedMismatch);
            }
            if attempt.outcome.is_some() {
                return Err(ReducerError::ModelAttemptAlreadyTerminal);
            }
            if attempt
                .terminal_detail
                .as_ref()
                .is_some_and(|terminal| terminal.outcome() != *outcome)
            {
                return Err(ReducerError::ProviderTerminalDetailMismatch);
            }
            if attempt.response_rejection.is_some() && *outcome != ModelAttemptOutcome::Completed {
                return Err(ReducerError::ProviderTerminalDetailMismatch);
            }
            Ok(ReducerEvent::ModelAttemptTerminalRecorded {
                attempt_id: attempt_id.clone(),
                outcome: *outcome,
            })
        }
        ReducerAction::RecordProviderTerminalDetail {
            attempt_id,
            terminal,
        } => {
            let attempt = active_attempt(turn, attempt_id)?;
            if attempt.dispatch_not_started.is_some() {
                return Err(ReducerError::ProviderDispatchNotStartedMismatch);
            }
            if attempt.outcome.is_some() {
                return Err(ReducerError::ModelAttemptAlreadyTerminal);
            }
            if attempt.terminal_detail.is_some() {
                return Err(ReducerError::ProviderTerminalDetailAlreadyRecorded);
            }
            if attempt.response_rejection.is_some()
                && terminal.outcome() != ModelAttemptOutcome::Completed
            {
                return Err(ReducerError::ProviderTerminalDetailMismatch);
            }
            if matches!(
                terminal.cause(),
                Some(crate::ProviderTerminalCause::NotDispatched)
            ) {
                if turn.lifecycle != TurnLifecycle::Interrupting {
                    return Err(ReducerError::InterruptNotRequested);
                }
                if attempt.transport_ended
                    || !attempt.assistant_items.is_empty()
                    || !attempt.tool_calls.is_empty()
                    || !attempt.usage.is_empty()
                    || !attempt.diagnostics.is_empty()
                {
                    return Err(ReducerError::ProviderTerminalDetailMismatch);
                }
            }
            Ok(ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: attempt_id.clone(),
                terminal: terminal.clone(),
            })
        }
        ReducerAction::RecordProviderUsage { attempt_id, usage } => {
            let attempt = active_attempt(turn, attempt_id)?;
            ensure_attempt_accepts_items(attempt)?;
            if attempt.usage.len() >= MAX_PROVIDER_USAGE_FACTS_PER_ATTEMPT {
                return Err(ReducerError::ProviderUsageLimitExceeded);
            }
            if attempt
                .usage
                .last()
                .is_some_and(|usage| usage.finality() == UsageFinality::Final)
            {
                return Err(ReducerError::ProviderUsageAfterFinal);
            }
            Ok(ReducerEvent::ProviderUsageRecorded {
                attempt_id: attempt_id.clone(),
                usage: usage.clone(),
            })
        }
        ReducerAction::RecordProviderDiagnostic {
            attempt_id,
            diagnostic,
        } => {
            let attempt = active_attempt(turn, attempt_id)?;
            ensure_attempt_accepts_items(attempt)?;
            if attempt.diagnostics.len() >= MAX_PROVIDER_DIAGNOSTICS_PER_ATTEMPT {
                return Err(ReducerError::ProviderDiagnosticLimitExceeded);
            }
            Ok(ReducerEvent::ProviderDiagnosticRecorded {
                attempt_id: attempt_id.clone(),
                diagnostic: diagnostic.clone(),
            })
        }
        ReducerAction::RecordProviderResponseRejection {
            attempt_id,
            rejection,
        } => {
            let attempt = active_attempt(turn, attempt_id)?;
            ensure_attempt_accepts_items(attempt)?;
            let (actual_bytes, limit_bytes) = match rejection {
                ResponseRejection::AssistantTextCapacityExceeded {
                    actual_bytes,
                    limit_bytes,
                }
                | ResponseRejection::ToolArgumentsCapacityExceeded {
                    actual_bytes,
                    limit_bytes,
                }
                | ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes,
                    limit_bytes,
                } => (actual_bytes, limit_bytes),
            };
            if *limit_bytes == 0
                || actual_bytes <= limit_bytes
                || attempt.response_rejection.is_some()
                || attempt.terminal_detail.is_some()
                || !attempt.assistant_items.is_empty()
                || !attempt.tool_calls.is_empty()
            {
                return Err(ReducerError::InvalidProviderResponseRejection);
            }
            Ok(ReducerEvent::ProviderResponseRejectionRecorded {
                attempt_id: attempt_id.clone(),
                rejection: *rejection,
            })
        }
        ReducerAction::CommitAssistantItem { attempt_id, item } => {
            let attempt = active_attempt(turn, attempt_id)?;
            ensure_attempt_accepts_items(attempt)?;
            if attempt.response_rejection.is_some() {
                return Err(ReducerError::ProviderBatchAcceptanceForbidden);
            }
            if attempt
                .assistant_items
                .iter()
                .any(|assistant_item_id| assistant_item_id == item.assistant_item_id())
            {
                return Err(ReducerError::AssistantItemAlreadyCommitted);
            }
            Ok(ReducerEvent::AssistantItemCommitted {
                attempt_id: attempt_id.clone(),
                item: item.clone(),
            })
        }
        ReducerAction::RecordToolProposal {
            attempt_id,
            proposal,
        } => {
            let attempt = active_attempt(turn, attempt_id)?;
            ensure_attempt_accepts_items(attempt)?;
            if attempt.response_rejection.is_some() {
                return Err(ReducerError::ProviderBatchAcceptanceForbidden);
            }
            if attempt
                .tool_calls
                .iter()
                .any(|tool_call| tool_call.tool_call_id() == proposal.tool_call_id())
            {
                return Err(ReducerError::DuplicateToolProposal);
            }
            Ok(ReducerEvent::ToolProposalRecorded {
                attempt_id: attempt_id.clone(),
                proposal: proposal.clone(),
            })
        }
        ReducerAction::RecordToolIntent { attempt_id, intent } => {
            let attempt = active_attempt(turn, attempt_id)?;
            let tool_call = tool_call(attempt, intent.tool_call_id())?;
            if tool_call.intent.is_some() {
                return Err(ReducerError::ToolIntentAlreadyRecorded);
            }
            if tool_call.committed_outcome.is_some() {
                return Err(ReducerError::ToolOutcomeAlreadyCommitted);
            }
            Ok(ReducerEvent::ToolIntentRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: intent.tool_call_id().clone(),
                intent: intent.clone(),
            })
        }
        ReducerAction::RecordHookIntent { attempt_id, intent } => {
            let attempt = active_attempt(turn, attempt_id)?;
            ensure_hook_intent_target(attempt, intent)?;
            if attempt
                .tool_calls
                .iter()
                .any(|tool_call| tool_call.tool_call_id() == intent.tool_call_id())
            {
                return Err(ReducerError::HookIntentIdCollision);
            }
            Ok(ReducerEvent::HookIntentRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: intent.tool_call_id().clone(),
                intent: intent.clone(),
            })
        }
        ReducerAction::CommitToolProposalRejection {
            attempt_id,
            tool_call_id,
            message,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            if tool_call.intent.is_some() {
                return Err(ReducerError::ToolIntentAlreadyRecorded);
            }
            if tool_call.committed_outcome.is_some() {
                return Err(ReducerError::ToolOutcomeAlreadyCommitted);
            }
            Ok(ReducerEvent::ToolProposalRejected {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                message: message.clone(),
            })
        }
        ReducerAction::ResolveToolAuthorization {
            attempt_id,
            tool_call_id,
            intent_digest,
            decision,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            ensure_intent_digest(tool_call, intent_digest)?;
            if tool_call.authorization.is_some() {
                return Err(ReducerError::ToolAuthorizationAlreadyResolved);
            }
            Ok(ReducerEvent::ToolAuthorizationResolved {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                decision: *decision,
            })
        }
        ReducerAction::RequestToolApprovalWithRules {
            attempt_id,
            tool_call_id,
            intent_digest,
            approval_id,
            ..
        }
        | ReducerAction::RequestToolApproval {
            attempt_id,
            tool_call_id,
            intent_digest,
            approval_id,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            ensure_intent_digest(tool_call, intent_digest)?;
            match tool_call.authorization {
                None => return Err(ReducerError::ToolAuthorizationMissing),
                Some(AuthorizationDecision::Denied) => {
                    return Err(ReducerError::ToolAuthorizationDenied);
                }
                Some(AuthorizationDecision::Allowed) => {}
            }
            if tool_call.approval.is_some() {
                return Err(ReducerError::ToolApprovalAlreadyRequested);
            }
            // The first approval may be a read. Every subsequent call in the
            // same attempt still belongs to that original request.
            let request_rules = match action {
                ReducerAction::RequestToolApprovalWithRules { request_rules, .. }
                    if state
                        .current_attempt()
                        .is_some_and(|attempt| attempt.request_rules.is_none()) =>
                {
                    Some(request_rules.clone())
                }
                _ => None,
            };
            Ok(ReducerEvent::ToolApprovalRequested {
                request_rules,
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                approval_id: approval_id.clone(),
            })
        }
        ReducerAction::ResolveToolApproval {
            attempt_id,
            tool_call_id,
            intent_digest,
            approval_id,
            decision,
            rejection_note,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            ensure_intent_digest(tool_call, intent_digest)?;
            let approval = tool_call
                .approval
                .as_ref()
                .ok_or(ReducerError::ToolApprovalMissing)?;
            if approval.approval_id != *approval_id {
                return Err(ReducerError::ApprovalIdMismatch);
            }
            if approval.intent_digest != *intent_digest {
                return Err(ReducerError::IntentDigestMismatch);
            }
            if approval.decision.is_some() {
                return Err(ReducerError::ToolApprovalAlreadyResolved);
            }
            validate_approval_rejection_note(*decision, rejection_note.as_deref())?;
            Ok(ReducerEvent::ToolApprovalResolved {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                approval_id: approval_id.clone(),
                decision: *decision,
                rejection_note: rejection_note.clone(),
            })
        }
        ReducerAction::PrepareToolEffect {
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            let intent = ensure_intent_digest(tool_call, intent_digest)?;
            ensure_effect_allowed(tool_call)?;
            let declared_position = intent
                .effects()
                .iter()
                .position(|effect| effect.effect_id() == effect_id)
                .ok_or(ReducerError::EffectIdMismatch)?;
            if declared_position != tool_call.effects.len()
                || tool_call.effect().is_some_and(|effect| {
                    effect.phase() != ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
                })
            {
                return Err(ReducerError::EffectOrderMismatch);
            }
            Ok(ReducerEvent::ToolEffectPrepared {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                effect_id: effect_id.clone(),
            })
        }
        ReducerAction::StartToolEffect {
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            let intent = ensure_intent_digest(tool_call, intent_digest)?;
            ensure_effect_allowed(tool_call)?;
            let effect = tool_call
                .effects
                .last()
                .ok_or(ReducerError::EffectPhaseMismatch)?;
            ensure_effect_identity(effect, intent_digest, effect_id)?;
            if effect.phase != ToolEffectPhase::Prepared {
                return Err(ReducerError::EffectPhaseMismatch);
            }
            if intent.normalized_operation() == MANAGED_MUTATION_OPERATION_NAME_V1
                && !state
                    .managed_mutations
                    .iter()
                    .enumerate()
                    .any(|(index, record)| {
                        let binding = record.tool_intent();
                        binding.session_id() == state.session_id()
                            && binding.turn_id() == turn.id()
                            && binding.attempt_id() == attempt_id
                            && binding.tool_call_id() == tool_call_id
                            && binding.intent_digest() == intent_digest
                            && binding.effect_id() == effect_id
                            && state.managed_mutation_phases[index]
                                == crate::mutation::ManagedMutationPhase::Prepared
                            && state.managed_mutation_settlements[index].is_none()
                    })
            {
                return Err(ReducerError::ManagedMutationNotPrepared);
            }
            Ok(ReducerEvent::ToolEffectExecutionStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                effect_id: effect_id.clone(),
            })
        }
        ReducerAction::RecordToolEffectOutcome {
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
            outcome,
            result,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            ensure_intent_digest(tool_call, intent_digest)?;
            let effect = tool_call
                .effects
                .last()
                .ok_or(ReducerError::EffectPhaseMismatch)?;
            ensure_effect_identity(effect, intent_digest, effect_id)?;
            if effect.phase != ToolEffectPhase::Started {
                return Err(ReducerError::EffectPhaseMismatch);
            }
            if let Some(index) = state.managed_mutations.iter().position(|record| {
                let binding = record.tool_intent();
                binding.session_id() == state.session_id()
                    && binding.turn_id() == turn.id()
                    && binding.attempt_id() == attempt_id
                    && binding.tool_call_id() == tool_call_id
                    && binding.intent_digest() == intent_digest
                    && binding.effect_id() == effect_id
            }) {
                let status = state.managed_mutation_settlements[index]
                    .map(|settlement| match settlement {
                        ManagedMutationSettlement::Conflict(_) => ManagedMutationStatus::Conflict,
                        ManagedMutationSettlement::RecoveryRequired(_) => {
                            ManagedMutationStatus::RecoveryRequired
                        }
                    })
                    .unwrap_or(match state.managed_mutation_phases[index] {
                        crate::mutation::ManagedMutationPhase::Prepared => {
                            ManagedMutationStatus::Prepared
                        }
                        crate::mutation::ManagedMutationPhase::Applied => {
                            ManagedMutationStatus::Applied
                        }
                        crate::mutation::ManagedMutationPhase::Finalized => {
                            ManagedMutationStatus::Finalized
                        }
                    });
                let matches_settlement = matches!(
                    (*outcome, status),
                    (EffectOutcome::Applied, ManagedMutationStatus::Finalized)
                        | (EffectOutcome::Failed, ManagedMutationStatus::Conflict)
                        | (
                            EffectOutcome::OutcomeUnknown,
                            ManagedMutationStatus::RecoveryRequired
                        )
                );
                if !matches_settlement {
                    return Err(if *outcome == EffectOutcome::Applied {
                        ReducerError::ManagedMutationNotFinalized
                    } else {
                        ReducerError::ManagedMutationSettlementMismatch
                    });
                }
            }
            if matches!(
                effect.recovery,
                crate::tool::EffectRecovery::ReconcileBeforeRetry
                    | crate::tool::EffectRecovery::ManualRecovery
            ) && *outcome == EffectOutcome::TimedOut
            {
                return Err(ReducerError::EffectPhaseMismatch);
            }
            Ok(ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                effect_id: effect_id.clone(),
                outcome: *outcome,
                result: result.clone(),
            })
        }
        ReducerAction::RejectStaleManagedEdit {
            attempt_id,
            tool_call_id,
            intent_digest,
        } => {
            let call = active_tool_call(turn, attempt_id, tool_call_id)?;
            let intent = ensure_intent_digest(call, intent_digest)?;
            ensure_effect_allowed(call)?;
            if intent.normalized_operation() != MANAGED_MUTATION_OPERATION_NAME_V1
                || !matches!(call.effects(), [effect] if effect.phase() == ToolEffectPhase::Prepared)
            {
                return Err(ReducerError::ManagedMutationEffectNotPrepared);
            }
            if state.managed_mutations.iter().any(|record| {
                let binding = record.tool_intent();
                binding.attempt_id() == attempt_id && binding.tool_call_id() == tool_call_id
            }) {
                return Err(ReducerError::ManagedMutationAlreadyPrepared);
            }
            Ok(ReducerEvent::ToolOutcomeCommitted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::ProposalRejected {
                        message: "This edit did not run. The applicable rules changed or could not be confirmed. Review the current instructions for the affected paths. More specific rules take precedence. Propose a new edit only if appropriate.".to_owned(),
                    },
                }),
            })
        }
        ReducerAction::CommitToolOutcome {
            attempt_id,
            tool_call_id,
            intent_digest,
        } => {
            let tool_call = active_tool_call(turn, attempt_id, tool_call_id)?;
            ensure_intent_digest(tool_call, intent_digest)?;
            if tool_call.committed_outcome.is_some() {
                return Err(ReducerError::ToolOutcomeAlreadyCommitted);
            }
            let outcome =
                derive_tool_outcome(tool_call, turn.lifecycle == TurnLifecycle::Interrupting)?;
            Ok(ReducerEvent::ToolOutcomeCommitted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                outcome,
            })
        }
        ReducerAction::PrepareWorkspaceMutation { record } => {
            let binding = record.tool_intent();
            if state.managed_mutations.iter().any(|existing| {
                existing.tool_intent().effect_id() == binding.effect_id()
                    && existing.mutation_id() != record.mutation_id()
            }) {
                return Err(ReducerError::ManagedMutationEffectAlreadyBound);
            }
            if state
                .managed_mutations
                .iter()
                .enumerate()
                .any(|(index, existing)| {
                    existing.workspace_id() == record.workspace_id()
                        && (managed_mutation_touches_path(existing, record.relative_target())
                            || record.move_destination().is_some_and(|destination| {
                                managed_mutation_touches_path(existing, destination)
                            }))
                        && state.managed_mutation_phases[index]
                            != crate::mutation::ManagedMutationPhase::Finalized
                })
            {
                return Err(ReducerError::ManagedMutationTargetBusy);
            }
            if binding.session_id() != state.session_id()
                || binding.turn_id() != turn.id()
                || state
                    .managed_mutations
                    .iter()
                    .any(|existing| existing.mutation_id() == record.mutation_id())
            {
                return if state
                    .managed_mutations
                    .iter()
                    .any(|existing| existing.mutation_id() == record.mutation_id())
                {
                    Err(ReducerError::ManagedMutationAlreadyPrepared)
                } else {
                    Err(ReducerError::ManagedMutationIdentityMismatch)
                };
            }
            let tool_call = active_tool_call(turn, binding.attempt_id(), binding.tool_call_id())?;
            let intent = ensure_intent_digest(tool_call, binding.intent_digest())?;
            if tool_call.committed_outcome().is_some() {
                return Err(ReducerError::ToolOutcomeAlreadyCommitted);
            }
            if !intent.has_canonical_digest_v1() {
                return Err(ReducerError::ManagedMutationIntentNotCanonical);
            }
            if intent.normalized_operation() != MANAGED_MUTATION_OPERATION_NAME_V1
                || intent.normalized_arguments() != record.canonical_intent_arguments()
            {
                return Err(ReducerError::ManagedMutationIntentArgumentsMismatch);
            }
            if !tool_call.effects().iter().any(|effect| {
                effect.effect_id() == binding.effect_id()
                    && effect.intent_digest() == binding.intent_digest()
                    && effect.phase() == ToolEffectPhase::Prepared
            }) {
                return Err(ReducerError::ManagedMutationEffectNotPrepared);
            }
            Ok(ReducerEvent::WorkspaceMutationPrepared {
                record: record.clone(),
            })
        }
        ReducerAction::RecordWorkspaceMutationApplied { mutation_id } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .ok_or(ReducerError::ManagedMutationNotPrepared)?;
            if state.managed_mutation_phases[index]
                != crate::mutation::ManagedMutationPhase::Prepared
                || state.managed_mutation_settlements[index].is_some()
            {
                return Err(ReducerError::ManagedMutationNotPrepared);
            }
            let record = &state.managed_mutations[index];
            let binding = record.tool_intent();
            let tool_call = active_tool_call(turn, binding.attempt_id(), binding.tool_call_id())?;
            ensure_intent_digest(tool_call, binding.intent_digest())?;
            if !tool_call.effects().iter().any(|effect| {
                effect.effect_id() == binding.effect_id()
                    && effect.intent_digest() == binding.intent_digest()
                    && effect.phase() == ToolEffectPhase::Started
            }) {
                return Err(ReducerError::EffectPhaseMismatch);
            }
            Ok(ReducerEvent::WorkspaceMutationApplied {
                mutation_id: mutation_id.clone(),
            })
        }
        ReducerAction::FinalizeWorkspaceMutation { mutation_id } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .ok_or(ReducerError::ManagedMutationNotApplied)?;
            if state.managed_mutation_phases[index]
                != crate::mutation::ManagedMutationPhase::Applied
                || state.managed_mutation_settlements[index].is_some()
            {
                return Err(ReducerError::ManagedMutationNotApplied);
            }
            Ok(ReducerEvent::WorkspaceMutationFinalized {
                mutation_id: mutation_id.clone(),
            })
        }
        ReducerAction::RecordWorkspaceMutationConflict {
            mutation_id,
            reason,
        } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .ok_or(ReducerError::ManagedMutationNotPrepared)?;
            if state.managed_mutation_settlements[index].is_some()
                || state.managed_mutation_phases[index]
                    != crate::mutation::ManagedMutationPhase::Prepared
            {
                return Err(ReducerError::ManagedMutationAlreadySettled);
            }
            let binding = state.managed_mutations[index].tool_intent();
            let tool_call = active_tool_call(turn, binding.attempt_id(), binding.tool_call_id())?;
            ensure_intent_digest(tool_call, binding.intent_digest())?;
            if !tool_call.effects().iter().any(|effect| {
                effect.effect_id() == binding.effect_id()
                    && effect.intent_digest() == binding.intent_digest()
                    && effect.phase() == ToolEffectPhase::Started
            }) {
                return Err(ReducerError::EffectPhaseMismatch);
            }
            Ok(ReducerEvent::WorkspaceMutationConflictRecorded {
                mutation_id: mutation_id.clone(),
                reason: *reason,
            })
        }
        ReducerAction::RequireWorkspaceMutationRecovery {
            mutation_id,
            reason,
        } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .ok_or(ReducerError::ManagedMutationNotPrepared)?;
            if state.managed_mutation_settlements[index].is_some()
                || state.managed_mutation_phases[index]
                    == crate::mutation::ManagedMutationPhase::Finalized
            {
                return Err(ReducerError::ManagedMutationAlreadySettled);
            }
            let binding = state.managed_mutations[index].tool_intent();
            let tool_call = active_tool_call(turn, binding.attempt_id(), binding.tool_call_id())?;
            ensure_intent_digest(tool_call, binding.intent_digest())?;
            if !tool_call.effects().iter().any(|effect| {
                effect.effect_id() == binding.effect_id()
                    && effect.intent_digest() == binding.intent_digest()
                    && effect.phase() == ToolEffectPhase::Started
            }) {
                return Err(ReducerError::EffectPhaseMismatch);
            }
            Ok(ReducerEvent::WorkspaceMutationRecoveryRequired {
                mutation_id: mutation_id.clone(),
                reason: *reason,
            })
        }
        ReducerAction::BeginTurnCommit => {
            if turn
                .attempts
                .iter()
                .any(|attempt| attempt.outcome == Some(ModelAttemptOutcome::OutcomeUnknown))
            {
                return Err(ReducerError::UnresolvedOutcomeUnknown);
            }
            if turn
                .attempts
                .iter()
                .flat_map(|attempt| &attempt.tool_calls)
                .any(ToolCallState::has_unknown_effect_outcome)
            {
                return Err(ReducerError::UnresolvedEffectOutcomeUnknown);
            }
            if turn
                .attempts
                .iter()
                .flat_map(|attempt| &attempt.tool_calls)
                .any(|tool_call| tool_call.committed_outcome.is_none())
            {
                return Err(ReducerError::UnresolvedToolProposal);
            }
            let attempt = turn
                .attempts
                .last()
                .ok_or(ReducerError::NoActiveModelAttempt)?;
            if !attempt.transport_ended
                || attempt.outcome != Some(ModelAttemptOutcome::Completed)
                || attempt.assistant_items.is_empty()
                || attempt
                    .tool_calls
                    .iter()
                    .any(|tool_call| tool_call.committed_outcome.is_none())
            {
                return Err(ReducerError::AttemptNotReadyForCommit);
            }
            Ok(ReducerEvent::TurnCommitStarted)
        }
        ReducerAction::CommitTurn => {
            if turn.lifecycle != TurnLifecycle::Committing {
                return Err(ReducerError::TurnCommitNotStarted);
            }
            Ok(ReducerEvent::TurnCommitted)
        }
        ReducerAction::RequestTurnInterrupt => {
            if turn.lifecycle != TurnLifecycle::Active {
                return Err(ReducerError::InterruptInProgress);
            }
            Ok(ReducerEvent::TurnInterruptRequested)
        }
        ReducerAction::InterruptTurn => {
            if turn.lifecycle == TurnLifecycle::Active {
                return Err(ReducerError::InterruptNotRequested);
            }
            if turn.lifecycle == TurnLifecycle::Interrupting
                && (turn.attempts.iter().any(|attempt| !attempt.is_closed())
                    || turn
                        .attempts
                        .iter()
                        .flat_map(|attempt| &attempt.tool_calls)
                        .any(|tool_call| {
                            tool_call.committed_outcome.is_none()
                                || tool_call.has_unknown_effect_outcome()
                        }))
            {
                return Err(ReducerError::InterruptNotSettled);
            }
            Ok(ReducerEvent::TurnInterrupted)
        }
        ReducerAction::FailTurn { reason } => Ok(ReducerEvent::TurnFailed { reason: *reason }),
        ReducerAction::RequireRecovery => Ok(ReducerEvent::RecoveryRequired),
        ReducerAction::StartLocalShell { .. } | ReducerAction::CompleteLocalShell { .. } => {
            Err(ReducerError::LocalShellLifecycleMismatch)
        }
    }
}

fn decide_provider_dispatch_not_started(
    state: &SessionState,
    attempt_id: &ModelAttemptId,
    dispatch_not_started: &ProviderDispatchNotStarted,
) -> Result<ReducerEvent, ReducerError> {
    // Apply the same Turn lifecycle rules as the Failed event in this batch.
    decide(state, &ReducerAction::FailTurn { reason: None })?;
    let turn = state
        .current_turn
        .as_ref()
        .expect("FailTurn requires a Turn");
    if !matches!(
        turn.lifecycle,
        TurnLifecycle::Active | TurnLifecycle::Interrupting
    ) {
        return Err(ReducerError::ProviderDispatchNotStartedMismatch);
    }
    let attempt = active_attempt(turn, attempt_id)?;
    if attempt.dispatch_not_started.is_some()
        || attempt.transport_ended
        || attempt.outcome.is_some()
        || attempt.terminal_detail.is_some()
        || attempt.response_rejection.is_some()
        || !attempt.usage.is_empty()
        || !attempt.diagnostics.is_empty()
        || !attempt.assistant_items.is_empty()
        || !attempt.tool_calls.is_empty()
    {
        return Err(ReducerError::ProviderDispatchNotStartedMismatch);
    }
    Ok(ReducerEvent::ProviderDispatchNotStartedRecorded {
        attempt_id: attempt_id.clone(),
        dispatch_not_started: dispatch_not_started.clone(),
    })
}

fn active_attempt<'a>(
    turn: &'a TurnState,
    requested: &ModelAttemptId,
) -> Result<&'a ModelAttemptState, ReducerError> {
    let attempt = turn
        .attempts
        .last()
        .ok_or(ReducerError::NoActiveModelAttempt)?;
    if attempt.id != *requested {
        return Err(ReducerError::AttemptNotActive {
            requested: requested.clone(),
            active: attempt.id.clone(),
        });
    }
    Ok(attempt)
}

fn tool_call<'a>(
    attempt: &'a ModelAttemptState,
    tool_call_id: &ToolCallId,
) -> Result<&'a ToolCallState, ReducerError> {
    attempt
        .tool_calls
        .iter()
        .find(|tool_call| tool_call.tool_call_id() == tool_call_id)
        .ok_or(ReducerError::ToolCallNotFound)
}

fn active_tool_call<'a>(
    turn: &'a TurnState,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
) -> Result<&'a ToolCallState, ReducerError> {
    tool_call(active_attempt(turn, attempt_id)?, tool_call_id)
}

fn ensure_hook_intent_target(
    attempt: &ModelAttemptState,
    intent: &ToolIntent,
) -> Result<(), ReducerError> {
    if intent.principal().kind() != ToolPrincipalKind::Hook {
        return Err(ReducerError::HookIntentNotLocal);
    }
    if !intent.has_canonical_digest_v1() {
        return Err(ReducerError::HookIntentNotLocal);
    }
    if !attempt.is_closed() || attempt.outcome != Some(ModelAttemptOutcome::Completed) {
        return Err(ReducerError::HookIntentAttemptNotSettled);
    }
    if attempt.tool_calls.is_empty()
        || attempt.tool_calls.iter().any(|tool_call| {
            let is_hook = tool_call
                .intent
                .as_ref()
                .is_some_and(|intent| intent.principal().kind() == ToolPrincipalKind::Hook);
            !is_hook
                && (tool_call.committed_outcome.is_none() || tool_call.has_unknown_effect_outcome())
        })
    {
        return Err(ReducerError::HookIntentAttemptNotSettled);
    }
    Ok(())
}

fn ensure_intent_digest<'a>(
    tool_call: &'a ToolCallState,
    intent_digest: &IntentDigest,
) -> Result<&'a ToolIntent, ReducerError> {
    let intent = tool_call
        .intent
        .as_ref()
        .ok_or(ReducerError::ToolIntentMissing)?;
    if intent.digest() != intent_digest {
        return Err(ReducerError::IntentDigestMismatch);
    }
    Ok(intent)
}

fn validate_approval_rejection_note(
    decision: ApprovalDecision,
    rejection_note: Option<&str>,
) -> Result<(), ReducerError> {
    if rejection_note.is_some_and(|note| {
        decision != ApprovalDecision::Deny
            || note.trim().is_empty()
            || note.len() > MAX_CONTEXT_FRAGMENT_BYTES
    }) {
        return Err(ReducerError::InvalidApprovalRejectionNote);
    }
    Ok(())
}

fn ensure_effect_allowed(tool_call: &ToolCallState) -> Result<(), ReducerError> {
    if tool_call.committed_outcome.is_some() {
        return Err(ReducerError::ToolOutcomeAlreadyCommitted);
    }
    match tool_call.authorization {
        None => return Err(ReducerError::ToolAuthorizationMissing),
        Some(AuthorizationDecision::Denied) => {
            return Err(ReducerError::ToolAuthorizationDenied);
        }
        Some(AuthorizationDecision::Allowed) => {}
    }
    if tool_call
        .intent
        .as_ref()
        .is_some_and(is_approval_free_builtin_intent)
    {
        return Ok(());
    }
    match tool_call
        .approval
        .as_ref()
        .and_then(|approval| approval.decision)
    {
        Some(ApprovalDecision::AllowOnce | ApprovalDecision::StandingGrant) => Ok(()),
        Some(ApprovalDecision::Deny) | None => Err(ReducerError::ToolApprovalNotGranted),
    }
}

fn ensure_effect_identity(
    effect: &ToolEffectState,
    intent_digest: &IntentDigest,
    effect_id: &EffectId,
) -> Result<(), ReducerError> {
    if effect.intent_digest != *intent_digest {
        return Err(ReducerError::IntentDigestMismatch);
    }
    if effect.effect_id != *effect_id {
        return Err(ReducerError::EffectIdMismatch);
    }
    Ok(())
}

fn derive_tool_outcome(
    tool_call: &ToolCallState,
    interrupting: bool,
) -> Result<CanonicalToolOutcome, ReducerError> {
    if interrupting && tool_call.effects.is_empty() {
        return match (
            tool_call.authorization,
            tool_call
                .approval
                .as_ref()
                .and_then(|approval| approval.decision),
        ) {
            (Some(AuthorizationDecision::Denied), _) => {
                Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::AuthorizationDenied,
                }))
            }
            (Some(AuthorizationDecision::Allowed), Some(ApprovalDecision::Deny)) => {
                Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::ApprovalDenied,
                }))
            }
            _ => derive_effect_outcome(tool_call, true),
        };
    }
    match tool_call.authorization {
        Some(AuthorizationDecision::Denied) => {
            Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::AuthorizationDenied,
            }))
        }
        None => Err(ReducerError::ToolAuthorizationMissing),
        Some(AuthorizationDecision::Allowed) => {
            if tool_call
                .intent
                .as_ref()
                .is_some_and(is_approval_free_builtin_intent)
            {
                return derive_effect_outcome(tool_call, interrupting);
            }
            match tool_call
                .approval
                .as_ref()
                .and_then(|approval| approval.decision)
            {
                Some(ApprovalDecision::Deny) => {
                    Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                        reason: ToolNotExecutedReason::ApprovalDenied,
                    }))
                }
                Some(ApprovalDecision::AllowOnce | ApprovalDecision::StandingGrant) => {
                    derive_effect_outcome(tool_call, interrupting)
                }
                None => Err(ReducerError::ToolApprovalMissing),
            }
        }
    }
}

fn derive_effect_outcome(
    tool_call: &ToolCallState,
    interrupting: bool,
) -> Result<CanonicalToolOutcome, ReducerError> {
    let intent = tool_call
        .intent
        .as_ref()
        .ok_or(ReducerError::ToolIntentMissing)?;
    if intent.effects().len() == 1 {
        return match tool_call.effect() {
            Some(effect) if matches!(effect.phase, ToolEffectPhase::OutcomeRecorded(_)) => {
                let ToolEffectPhase::OutcomeRecorded(outcome) = effect.phase else {
                    unreachable!("the match guard requires an observed outcome")
                };
                Ok(CanonicalToolOutcome::Effect(EffectToolOutcome {
                    effect_id: effect.effect_id.clone(),
                    outcome,
                    result: effect.result.clone(),
                }))
            }
            Some(effect) if effect.phase == ToolEffectPhase::Prepared && interrupting => {
                Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::InterruptedBeforeStart,
                }))
            }
            None if interrupting => Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::InterruptedBeforeStart,
            })),
            Some(_) | None => Err(ReducerError::ToolOutcomeNotReady),
        };
    }

    let mut dispositions = Vec::with_capacity(intent.effects().len());
    let mut stop_reason = None;
    for (index, planned) in intent.effects().iter().enumerate() {
        if let Some(reason) = stop_reason {
            dispositions.push(EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: planned.effect_id().clone(),
                reason,
            }));
            continue;
        }
        match tool_call.effects.get(index) {
            Some(effect) if effect.effect_id() != planned.effect_id() => {
                return Err(ReducerError::EffectOrderMismatch);
            }
            Some(effect) => match effect.phase() {
                ToolEffectPhase::OutcomeRecorded(outcome) => {
                    dispositions.push(EffectDisposition::Observed(EffectToolOutcome {
                        effect_id: effect.effect_id().clone(),
                        outcome,
                        result: effect.result.clone(),
                    }));
                    if outcome != EffectOutcome::Applied {
                        stop_reason = Some(if effect.outcome_recorded_during_interrupt {
                            EffectNotExecutedReason::InterruptedBeforeStart
                        } else {
                            EffectNotExecutedReason::PriorEffectDidNotApply
                        });
                    }
                }
                ToolEffectPhase::Prepared if interrupting => {
                    dispositions.push(EffectDisposition::NotExecuted(EffectNotExecuted {
                        effect_id: effect.effect_id().clone(),
                        reason: EffectNotExecutedReason::InterruptedBeforeStart,
                    }));
                    stop_reason = Some(EffectNotExecutedReason::InterruptedBeforeStart);
                }
                ToolEffectPhase::Prepared | ToolEffectPhase::Started => {
                    return Err(ReducerError::ToolOutcomeNotReady);
                }
            },
            None if interrupting => {
                dispositions.push(EffectDisposition::NotExecuted(EffectNotExecuted {
                    effect_id: planned.effect_id().clone(),
                    reason: EffectNotExecutedReason::InterruptedBeforeStart,
                }));
                stop_reason = Some(EffectNotExecutedReason::InterruptedBeforeStart);
            }
            None => return Err(ReducerError::ToolOutcomeNotReady),
        }
    }
    let outcome =
        EffectsToolOutcome::new(dispositions).map_err(|_| ReducerError::ToolOutcomeNotReady)?;
    Ok(CanonicalToolOutcome::Effects(outcome))
}

fn ensure_attempt_accepts_items(attempt: &ModelAttemptState) -> Result<(), ReducerError> {
    if attempt.transport_ended
        || attempt.outcome.is_some()
        || attempt.dispatch_not_started.is_some()
    {
        Err(ReducerError::AttemptClosedForItems)
    } else {
        Ok(())
    }
}

fn evolve(state: &mut SessionState, event: &ReducerEvent) {
    match event {
        ReducerEvent::TurnStarted { turn_id } => {
            state.used_turn_ids.insert(turn_id.clone());
            state.current_turn = Some(TurnState {
                id: turn_id.clone(),
                lifecycle: TurnLifecycle::Active,
                failure_reason: None,
                attempts: Vec::new(),
                review: None,
                local_shell: None,
            });
        }
        ReducerEvent::TurnInputAccepted { .. } => {}
        ReducerEvent::ReviewStarted { review } => {
            state.used_turn_ids.insert(review.turn_id.clone());
            state.current_turn = Some(TurnState {
                id: review.turn_id.clone(),
                lifecycle: TurnLifecycle::Active,
                failure_reason: None,
                attempts: Vec::new(),
                review: Some(ReviewState {
                    started: review.clone(),
                    outcome: None,
                }),
                local_shell: None,
            });
        }
        ReducerEvent::ReviewOutcomeCommitted { review } => {
            let turn = active_turn_mut(state);
            let review_state = turn
                .review
                .as_mut()
                .expect("decide guarantees an active local review");
            review_state.outcome = Some(review.clone());
            turn.lifecycle = match review.outcome {
                EffectOutcome::Applied => TurnLifecycle::Terminal(TurnTerminalState::Committed),
                EffectOutcome::Cancelled | EffectOutcome::TimedOut => {
                    TurnLifecycle::Terminal(TurnTerminalState::Interrupted)
                }
                EffectOutcome::Failed => TurnLifecycle::Terminal(TurnTerminalState::Failed),
                // A settled review whose parent outcome is unknown is still a
                // terminal local action. Keep the explicit OutcomeUnknown in
                // ReviewState while allowing a subsequent ordinary Turn.
                EffectOutcome::OutcomeUnknown => {
                    TurnLifecycle::Terminal(TurnTerminalState::Interrupted)
                }
            };
        }
        ReducerEvent::LocalShellStarted { shell } => {
            state.used_turn_ids.insert(shell.turn_id.clone());
            state.current_turn = Some(TurnState {
                id: shell.turn_id.clone(),
                lifecycle: TurnLifecycle::Active,
                failure_reason: None,
                attempts: Vec::new(),
                review: None,
                local_shell: Some(LocalShellState {
                    started: shell.clone(),
                    outcome: None,
                }),
            });
        }
        ReducerEvent::LocalShellOutcomeCommitted { shell } => {
            let turn = active_turn_mut(state);
            let local_shell = turn
                .local_shell
                .as_mut()
                .expect("decide guarantees an active local shell Turn");
            local_shell.outcome = Some(shell.clone());
            turn.lifecycle = match shell.outcome {
                EffectOutcome::Applied => TurnLifecycle::Terminal(TurnTerminalState::Committed),
                EffectOutcome::Cancelled | EffectOutcome::TimedOut => {
                    TurnLifecycle::Terminal(TurnTerminalState::Interrupted)
                }
                EffectOutcome::Failed => TurnLifecycle::Terminal(TurnTerminalState::Failed),
                // The reduction appends RecoveryRequired in the same durable
                // transaction; this intermediate state is never published.
                EffectOutcome::OutcomeUnknown => TurnLifecycle::Active,
            };
        }
        ReducerEvent::ModelAttemptStarted { attempt_id } => {
            state.used_attempt_ids.insert(attempt_id.clone());
            active_turn_mut(state).attempts.push(ModelAttemptState {
                request_rules: None,
                id: attempt_id.clone(),
                selected_checkpoint_attempt_id: None,
                continuation_offer: None,
                transport_ended: false,
                outcome: None,
                terminal_detail: None,
                response_rejection: None,
                dispatch_not_started: None,
                retry_at_unix_ms: None,
                usage: Vec::new(),
                diagnostics: Vec::new(),
                provider_output_observation: None,
                assistant_items: Vec::new(),
                tool_calls: Vec::new(),
            });
        }
        ReducerEvent::ProviderContinuationSelected {
            checkpoint_attempt_id,
            ..
        } => {
            active_attempt_mut(state).selected_checkpoint_attempt_id =
                Some(checkpoint_attempt_id.clone());
        }
        ReducerEvent::ProviderContinuationOffered { offer, .. } => {
            active_attempt_mut(state).continuation_offer = Some(offer.clone());
        }
        ReducerEvent::ProviderDispatchNotStartedRecorded {
            dispatch_not_started,
            ..
        } => {
            active_attempt_mut(state).dispatch_not_started = Some(dispatch_not_started.clone());
        }
        ReducerEvent::ProviderRetryScheduled {
            retry_at_unix_ms, ..
        } => {
            active_attempt_mut(state).retry_at_unix_ms = Some(*retry_at_unix_ms);
        }
        ReducerEvent::ProviderTransportEnded { .. } => {
            active_attempt_mut(state).transport_ended = true;
        }
        ReducerEvent::ModelAttemptTerminalRecorded { outcome, .. } => {
            active_attempt_mut(state).outcome = Some(*outcome);
        }
        ReducerEvent::ProviderTerminalDetailRecorded { terminal, .. } => {
            active_attempt_mut(state).terminal_detail = Some(terminal.clone());
        }
        ReducerEvent::ProviderUsageRecorded { usage, .. } => {
            active_attempt_mut(state).usage.push(usage.clone());
        }
        ReducerEvent::ProviderDiagnosticRecorded { diagnostic, .. } => {
            active_attempt_mut(state)
                .diagnostics
                .push(diagnostic.clone());
        }
        ReducerEvent::ProviderResponseRejectionRecorded { rejection, .. } => {
            active_attempt_mut(state).response_rejection = Some(*rejection);
        }
        ReducerEvent::ProviderOutputObserved { observation, .. } => {
            active_attempt_mut(state).provider_output_observation = Some(observation.metadata());
        }
        ReducerEvent::AssistantItemCommitted { item, .. } => {
            active_attempt_mut(state)
                .assistant_items
                .push(item.assistant_item_id().clone());
        }
        ReducerEvent::ToolProposalRecorded { proposal, .. } => {
            active_attempt_mut(state)
                .tool_calls
                .push(ToolCallState::from_proposal(proposal.clone()));
        }
        ReducerEvent::ToolIntentRecorded {
            tool_call_id,
            intent,
            ..
        } => {
            active_tool_call_mut(state, tool_call_id).intent = Some(intent.clone());
        }
        ReducerEvent::HookIntentRecorded {
            tool_call_id,
            intent,
            ..
        } => {
            let proposal = ToolProposal::new(
                intent.tool_call_id().clone(),
                intent.normalized_operation().to_owned(),
                intent.normalized_arguments().to_owned(),
            )
            .expect("validated Hook intent fields form an internal proposal");
            let mut tool_call = ToolCallState::from_proposal(proposal);
            tool_call.intent = Some(intent.clone());
            active_attempt_mut(state).tool_calls.push(tool_call);
            debug_assert_eq!(intent.tool_call_id(), tool_call_id);
        }
        ReducerEvent::ToolAuthorizationResolved {
            tool_call_id,
            decision,
            ..
        } => {
            active_tool_call_mut(state, tool_call_id).authorization = Some(*decision);
        }
        ReducerEvent::ToolApprovalRequested {
            tool_call_id,
            intent_digest,
            approval_id,
            request_rules,
            ..
        } => {
            if let Some(rules) = request_rules {
                active_attempt_mut(state).request_rules = Some(rules.clone());
            }
            active_tool_call_mut(state, tool_call_id).approval = Some(ApprovalState {
                approval_id: approval_id.clone(),
                intent_digest: intent_digest.clone(),
                decision: None,
                rejection_note: None,
            });
        }
        ReducerEvent::ToolApprovalResolved {
            tool_call_id,
            decision,
            rejection_note,
            ..
        } => {
            let approval = active_tool_call_mut(state, tool_call_id)
                .approval
                .as_mut()
                .expect("decide guarantees a matching approval before evolve");
            approval.decision = Some(*decision);
            approval.rejection_note = rejection_note.clone();
        }
        ReducerEvent::ToolEffectPrepared {
            tool_call_id,
            intent_digest,
            effect_id,
            ..
        } => {
            let tool_call = active_tool_call_mut(state, tool_call_id);
            let recovery = tool_call
                .intent
                .as_ref()
                .expect("decide guarantees ToolIntent exists before evolve")
                .effects()
                .iter()
                .find(|effect| effect.effect_id() == effect_id)
                .expect("decide guarantees a declared effect before evolve")
                .recovery()
                .clone();
            tool_call.effects.push(ToolEffectState {
                effect_id: effect_id.clone(),
                intent_digest: intent_digest.clone(),
                recovery,
                phase: ToolEffectPhase::Prepared,
                result: None,
                outcome_recorded_during_interrupt: false,
            });
        }
        ReducerEvent::ToolEffectExecutionStarted { tool_call_id, .. } => {
            active_tool_call_mut(state, tool_call_id)
                .effects
                .last_mut()
                .expect("decide guarantees a prepared effect before evolve")
                .phase = ToolEffectPhase::Started;
        }
        ReducerEvent::ToolEffectOutcomeRecorded {
            tool_call_id,
            outcome,
            result,
            ..
        } => {
            let during_interrupt = state
                .current_turn
                .as_ref()
                .is_some_and(|turn| turn.lifecycle == TurnLifecycle::Interrupting);
            let effect = active_tool_call_mut(state, tool_call_id)
                .effects
                .last_mut()
                .expect("decide guarantees a started effect before evolve");
            effect.phase = ToolEffectPhase::OutcomeRecorded(*outcome);
            effect.result = result.clone();
            effect.outcome_recorded_during_interrupt = during_interrupt;
        }
        ReducerEvent::ToolOutcomeCommitted {
            tool_call_id,
            outcome,
            ..
        } => {
            active_tool_call_mut(state, tool_call_id).committed_outcome = Some(outcome.clone());
        }
        ReducerEvent::ToolProposalRejected {
            tool_call_id,
            message,
            ..
        } => {
            active_tool_call_mut(state, tool_call_id).committed_outcome =
                Some(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::ProposalRejected {
                        message: message.clone(),
                    },
                }));
        }
        ReducerEvent::WorkspaceMutationPrepared { record } => {
            state.managed_mutations.push(record.as_ref().clone());
            state
                .managed_mutation_phases
                .push(crate::mutation::ManagedMutationPhase::Prepared);
            state.managed_mutation_settlements.push(None);
        }
        ReducerEvent::WorkspaceMutationApplied { mutation_id } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .expect("decide guarantees a prepared managed mutation before evolve");
            state.managed_mutation_phases[index] = crate::mutation::ManagedMutationPhase::Applied;
        }
        ReducerEvent::WorkspaceMutationFinalized { mutation_id } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .expect("decide guarantees an applied managed mutation before evolve");
            state.managed_mutation_phases[index] = crate::mutation::ManagedMutationPhase::Finalized;
        }
        ReducerEvent::WorkspaceMutationConflictRecorded {
            mutation_id,
            reason,
        } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .expect("decide guarantees a managed mutation before evolve");
            state.managed_mutation_settlements[index] =
                Some(ManagedMutationSettlement::Conflict(*reason));
        }
        ReducerEvent::WorkspaceMutationRecoveryRequired {
            mutation_id,
            reason,
        } => {
            let index = state
                .managed_mutations
                .iter()
                .position(|record| record.mutation_id() == mutation_id)
                .expect("decide guarantees a managed mutation before evolve");
            state.managed_mutation_settlements[index] =
                Some(ManagedMutationSettlement::RecoveryRequired(*reason));
        }
        ReducerEvent::TurnCommitStarted => {
            active_turn_mut(state).lifecycle = TurnLifecycle::Committing;
        }
        ReducerEvent::TurnCommitted => {
            active_turn_mut(state).lifecycle =
                TurnLifecycle::Terminal(TurnTerminalState::Committed);
        }
        ReducerEvent::TurnInterruptRequested => {
            active_turn_mut(state).lifecycle = TurnLifecycle::Interrupting;
        }
        ReducerEvent::TurnInterrupted => {
            active_turn_mut(state).lifecycle =
                TurnLifecycle::Terminal(TurnTerminalState::Interrupted);
        }
        ReducerEvent::TurnFailed { reason } => {
            let turn = active_turn_mut(state);
            turn.lifecycle = TurnLifecycle::Terminal(TurnTerminalState::Failed);
            turn.failure_reason = *reason;
        }
        ReducerEvent::RecoveryRequired => {
            active_turn_mut(state).lifecycle =
                TurnLifecycle::Terminal(TurnTerminalState::RecoveryRequired);
        }
        ReducerEvent::ContextCompacted { summary } => {
            state.context_epoch = summary.context_epoch();
            state.compacted_ledger_entries = summary.covered_ledger_entries();
        }
        ReducerEvent::FailedContextCompactionRecorded { .. } => {}
    }
}

fn active_turn_mut(state: &mut SessionState) -> &mut TurnState {
    state
        .current_turn
        .as_mut()
        .expect("decide guarantees an active turn before evolve")
}

fn active_attempt_mut(state: &mut SessionState) -> &mut ModelAttemptState {
    active_turn_mut(state)
        .attempts
        .last_mut()
        .expect("decide guarantees an active model attempt before evolve")
}

fn active_tool_call_mut<'a>(
    state: &'a mut SessionState,
    tool_call_id: &ToolCallId,
) -> &'a mut ToolCallState {
    active_attempt_mut(state)
        .tool_calls
        .iter_mut()
        .find(|tool_call| tool_call.tool_call_id() == tool_call_id)
        .expect("decide guarantees a matching tool call before evolve")
}

pub(crate) fn apply_replayed_event(
    state: &mut SessionState,
    event: &ReducerEvent,
) -> Result<(), ReducerError> {
    if let ReducerEvent::ProviderContinuationSelected {
        attempt_id,
        checkpoint_attempt_id,
    } = event
    {
        let reachable =
            decide_provider_continuation_selection(state, attempt_id, checkpoint_attempt_id)?;
        if reachable != *event {
            return Err(ReducerError::ReplayEventMismatch);
        }
        evolve(state, event);
        return Ok(());
    }
    if let ReducerEvent::ProviderContinuationOffered { attempt_id, offer } = event {
        let reachable = decide_provider_continuation_offer(state, attempt_id, offer)?;
        if reachable != *event {
            return Err(ReducerError::ReplayEventMismatch);
        }
        evolve(state, event);
        return Ok(());
    }
    if let ReducerEvent::ProviderOutputObserved {
        attempt_id,
        observation,
    } = event
    {
        let reachable = decide_provider_output_observation(state, attempt_id, observation)?;
        if reachable != *event {
            return Err(ReducerError::ReplayEventMismatch);
        }
        evolve(state, event);
        return Ok(());
    }
    if let ReducerEvent::ProviderDispatchNotStartedRecorded {
        attempt_id,
        dispatch_not_started,
    } = event
    {
        let reachable =
            decide_provider_dispatch_not_started(state, attempt_id, dispatch_not_started)?;
        if reachable != *event {
            return Err(ReducerError::ReplayEventMismatch);
        }
        evolve(state, event);
        return Ok(());
    }
    if let ReducerEvent::TurnInputAccepted { turn_id } = event {
        let reachable = decide_turn_input(state, turn_id)?;
        if reachable != *event {
            return Err(ReducerError::ReplayEventMismatch);
        }
        evolve(state, event);
        return Ok(());
    }
    // OutcomeUnknown expands to an adjacent RecoveryRequired event when a
    // command is reduced. Replay validates and applies the recorded events one
    // at a time, so handle its first event without expanding it again.
    if let ReducerEvent::LocalShellOutcomeCommitted { shell } = event {
        let reachable = decide(
            state,
            &ReducerAction::CompleteLocalShell {
                shell: shell.clone(),
            },
        )?;
        if reachable != *event {
            return Err(ReducerError::ReplayEventMismatch);
        }
        evolve(state, event);
        return Ok(());
    }
    let action = match event {
        ReducerEvent::ProviderOutputObserved { .. }
        | ReducerEvent::ProviderContinuationSelected { .. }
        | ReducerEvent::ProviderContinuationOffered { .. } => unreachable!("handled above"),
        ReducerEvent::ReviewStarted { review } => ReducerAction::StartReview {
            review: review.clone(),
        },
        ReducerEvent::ReviewOutcomeCommitted { review } => ReducerAction::CompleteReview {
            review: review.clone(),
        },
        ReducerEvent::LocalShellOutcomeCommitted { shell } => ReducerAction::CompleteLocalShell {
            shell: shell.clone(),
        },
        ReducerEvent::LocalShellStarted { shell } => ReducerAction::StartLocalShell {
            shell: shell.clone(),
        },
        ReducerEvent::TurnStarted { turn_id } => ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        ReducerEvent::ModelAttemptStarted { attempt_id } => ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        ReducerEvent::ProviderRetryScheduled {
            attempt_id,
            retry_at_unix_ms,
        } => ReducerAction::ScheduleProviderRetry {
            attempt_id: attempt_id.clone(),
            retry_at_unix_ms: *retry_at_unix_ms,
        },
        ReducerEvent::ProviderTransportEnded { attempt_id } => {
            ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            }
        }
        ReducerEvent::ModelAttemptTerminalRecorded {
            attempt_id,
            outcome,
        } => ReducerAction::RecordModelAttemptTerminal {
            attempt_id: attempt_id.clone(),
            outcome: *outcome,
        },
        ReducerEvent::ProviderTerminalDetailRecorded {
            attempt_id,
            terminal,
        } => ReducerAction::RecordProviderTerminalDetail {
            attempt_id: attempt_id.clone(),
            terminal: terminal.clone(),
        },
        ReducerEvent::ProviderUsageRecorded { attempt_id, usage } => {
            ReducerAction::RecordProviderUsage {
                attempt_id: attempt_id.clone(),
                usage: usage.clone(),
            }
        }
        ReducerEvent::ProviderDiagnosticRecorded {
            attempt_id,
            diagnostic,
        } => ReducerAction::RecordProviderDiagnostic {
            attempt_id: attempt_id.clone(),
            diagnostic: diagnostic.clone(),
        },
        ReducerEvent::ProviderResponseRejectionRecorded {
            attempt_id,
            rejection,
        } => ReducerAction::RecordProviderResponseRejection {
            attempt_id: attempt_id.clone(),
            rejection: *rejection,
        },
        ReducerEvent::AssistantItemCommitted { attempt_id, item } => {
            ReducerAction::CommitAssistantItem {
                attempt_id: attempt_id.clone(),
                item: item.clone(),
            }
        }
        ReducerEvent::ToolProposalRecorded {
            attempt_id,
            proposal,
        } => ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        },
        ReducerEvent::ToolIntentRecorded {
            attempt_id, intent, ..
        } => ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        ReducerEvent::HookIntentRecorded {
            attempt_id, intent, ..
        } => ReducerAction::RecordHookIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        ReducerEvent::ToolProposalRejected {
            attempt_id,
            tool_call_id,
            message,
            ..
        } => ReducerAction::CommitToolProposalRejection {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            message: message.clone(),
        },
        ReducerEvent::ToolAuthorizationResolved {
            attempt_id,
            tool_call_id,
            intent_digest,
            decision,
        } => ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
            decision: *decision,
        },
        ReducerEvent::ToolApprovalRequested {
            attempt_id,
            tool_call_id,
            intent_digest,
            approval_id,
            request_rules,
        } => ReducerAction::request_approval(
            attempt_id,
            tool_call_id,
            intent_digest,
            approval_id,
            request_rules.clone(),
        ),
        ReducerEvent::ToolApprovalResolved {
            attempt_id,
            tool_call_id,
            intent_digest,
            approval_id,
            decision,
            rejection_note,
        } => ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
            approval_id: approval_id.clone(),
            decision: *decision,
            rejection_note: rejection_note.clone(),
        },
        ReducerEvent::ToolEffectPrepared {
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
        } => ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
            effect_id: effect_id.clone(),
        },
        ReducerEvent::ToolEffectExecutionStarted {
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
        } => ReducerAction::StartToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
            effect_id: effect_id.clone(),
        },
        ReducerEvent::ToolEffectOutcomeRecorded {
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
            outcome,
            result,
        } => ReducerAction::RecordToolEffectOutcome {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
            effect_id: effect_id.clone(),
            outcome: *outcome,
            result: result.clone(),
        },
        ReducerEvent::ToolOutcomeCommitted {
            attempt_id,
            tool_call_id,
            intent_digest,
            outcome:
                CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::ProposalRejected { .. },
                }),
        } => ReducerAction::RejectStaleManagedEdit {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
        },
        ReducerEvent::ToolOutcomeCommitted {
            attempt_id,
            tool_call_id,
            intent_digest,
            ..
        } => ReducerAction::CommitToolOutcome {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
        },
        ReducerEvent::WorkspaceMutationPrepared { record } => {
            ReducerAction::PrepareWorkspaceMutation {
                record: record.clone(),
            }
        }
        ReducerEvent::WorkspaceMutationApplied { mutation_id } => {
            ReducerAction::RecordWorkspaceMutationApplied {
                mutation_id: mutation_id.clone(),
            }
        }
        ReducerEvent::WorkspaceMutationFinalized { mutation_id } => {
            ReducerAction::FinalizeWorkspaceMutation {
                mutation_id: mutation_id.clone(),
            }
        }
        ReducerEvent::WorkspaceMutationConflictRecorded {
            mutation_id,
            reason,
        } => ReducerAction::RecordWorkspaceMutationConflict {
            mutation_id: mutation_id.clone(),
            reason: *reason,
        },
        ReducerEvent::WorkspaceMutationRecoveryRequired {
            mutation_id,
            reason,
        } => ReducerAction::RequireWorkspaceMutationRecovery {
            mutation_id: mutation_id.clone(),
            reason: *reason,
        },
        ReducerEvent::TurnCommitStarted => ReducerAction::BeginTurnCommit,
        ReducerEvent::TurnCommitted => ReducerAction::CommitTurn,
        ReducerEvent::TurnInterruptRequested => ReducerAction::RequestTurnInterrupt,
        ReducerEvent::TurnInterrupted => ReducerAction::InterruptTurn,
        ReducerEvent::TurnFailed { reason } => ReducerAction::FailTurn { reason: *reason },
        ReducerEvent::RecoveryRequired => ReducerAction::RequireRecovery,
        ReducerEvent::ContextCompacted { summary } => ReducerAction::CompactContext {
            summary: summary.clone(),
        },
        ReducerEvent::FailedContextCompactionRecorded {
            attempt_id,
            models,
            rejection,
            usage,
            elapsed_millis,
        } => ReducerAction::RecordFailedContextCompaction {
            attempt_id: attempt_id.clone(),
            models: models.clone(),
            rejection: *rejection,
            usage: usage.clone(),
            elapsed_millis: *elapsed_millis,
        },
        ReducerEvent::TurnInputAccepted { .. }
        | ReducerEvent::ProviderDispatchNotStartedRecorded { .. } => {
            unreachable!("turn input acceptance was handled above")
        }
    };
    let reachable = decide(state, &action)?;
    if reachable != *event {
        return Err(ReducerError::ReplayEventMismatch);
    }
    evolve(state, event);
    Ok(())
}

pub(crate) fn set_replayed_revision(state: &mut SessionState, revision: Revision) {
    state.revision = revision;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectRecovery, PlannedEffect, TASK_PLAN_OPERATION,
        ToolPrincipal, ToolPrincipalKind, USER_ASK_OPERATION,
    };
    use codepursuit_protocol::{ToolResultInjectionBoundary, ToolResultSensitivity, WorkspaceId};

    fn apply(state: &SessionState, action: ReducerAction) -> SessionState {
        reduce(
            state,
            ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap()
        .state
    }

    #[test]
    fn native_continuation_facts_replay_in_transaction_order() {
        let first = ModelAttemptId::new("continuation-replay-first").unwrap();
        let state = SessionState::new(SessionId::new("continuation-replay-session").unwrap());
        let state = apply(
            &state,
            ReducerAction::StartTurn {
                turn_id: TurnId::new("continuation-replay-turn").unwrap(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: first.clone(),
            },
        );
        let offer = ProviderContinuationOffer {
            original_input: Some(ProviderContinuationInput::new("input".to_owned()).unwrap()),
            checkpoint: ProviderContinuationCheckpoint::new("checkpoint".to_owned()).unwrap(),
        };
        let usage = ProviderUsage::new(
            crate::UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(1),
            Some(2),
            None,
            None,
            Some(3),
        )
        .unwrap();
        let reduction = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::RecordProviderBatch {
                    attempt_id: first.clone(),
                    continuation_offer: Some(offer),
                    observation: None,
                    assistant_items: Vec::new(),
                    proposals: Vec::new(),
                    usage: vec![usage],
                    diagnostics: Vec::new(),
                    terminal: ProviderTerminal::incomplete("continuation").unwrap(),
                },
            },
        )
        .unwrap();
        let mut replayed = state;
        for event in reduction.events() {
            apply_replayed_event(&mut replayed, event).unwrap();
        }
        set_replayed_revision(&mut replayed, reduction.state().revision());
        assert_eq!(&replayed, reduction.state());

        let reduction = reduce(
            &replayed,
            ReducerCommand {
                expected_revision: replayed.revision(),
                action: ReducerAction::StartNativeContinuation {
                    attempt_id: ModelAttemptId::new("continuation-replay-next").unwrap(),
                    checkpoint_attempt_id: first,
                },
            },
        )
        .unwrap();
        for event in reduction.events() {
            apply_replayed_event(&mut replayed, event).unwrap();
        }
        set_replayed_revision(&mut replayed, reduction.state().revision());
        assert_eq!(&replayed, reduction.state());
    }

    #[test]
    fn dispatch_not_started_and_failed_turn_share_one_reduction() {
        let attempt_id = ModelAttemptId::new("not-started-attempt").unwrap();
        let state = SessionState::new(SessionId::new("not-started-session").unwrap());
        let state = apply(
            &state,
            ReducerAction::StartTurn {
                turn_id: TurnId::new("not-started-turn").unwrap(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        for interrupt in [false, true] {
            let state = if interrupt {
                apply(&state, ReducerAction::RequestTurnInterrupt)
            } else {
                state.clone()
            };
            let fact = ProviderDispatchNotStarted::new("budget reached", false).unwrap();
            let reduction = reduce(
                &state,
                ReducerCommand {
                    expected_revision: state.revision(),
                    action: ReducerAction::RecordProviderDispatchNotStartedAndFail {
                        attempt_id: attempt_id.clone(),
                        dispatch_not_started: fact.clone(),
                    },
                },
            )
            .unwrap();
            assert_eq!(reduction.state().revision().0, state.revision().0 + 1);
            assert!(matches!(
                reduction.events(),
                [ReducerEvent::ProviderDispatchNotStartedRecorded {
                    attempt_id: recorded,
                    dispatch_not_started,
                }, ReducerEvent::TurnFailed { reason: None }]
                    if recorded == &attempt_id && dispatch_not_started == &fact
            ));
            assert!(reduction.events()[0].durable_event().is_none());
            let attempt = reduction.state().current_attempt().unwrap();
            assert_eq!(attempt.dispatch_not_started(), Some(&fact));
            assert_eq!(attempt.outcome(), None);
            assert!(!attempt.transport_ended());
            assert!(attempt.terminal_detail().is_none());
            assert!(attempt.usage().is_empty());
            assert_eq!(
                reduction.state().current_turn().unwrap().terminal(),
                Some(TurnTerminalState::Failed)
            );
        }
    }

    #[test]
    fn dispatch_not_started_cannot_contradict_an_observed_attempt() {
        let attempt_id = ModelAttemptId::new("observed-attempt").unwrap();
        let state = SessionState::new(SessionId::new("observed-session").unwrap());
        let state = apply(
            &state,
            ReducerAction::StartTurn {
                turn_id: TurnId::new("observed-turn").unwrap(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        let observations = vec![
            ReducerAction::RecordProviderUsage {
                attempt_id: attempt_id.clone(),
                usage: ProviderUsage::new(
                    crate::UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(1),
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap(),
            },
            ReducerAction::RecordProviderDiagnostic {
                attempt_id: attempt_id.clone(),
                diagnostic: ProviderDiagnostic::new(
                    "fixture.event",
                    ProviderDiagnosticDisposition::Informational,
                )
                .unwrap(),
            },
            ReducerAction::RecordProviderTerminalDetail {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
            ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ReducerAction::RecordModelAttemptTerminal {
                attempt_id: attempt_id.clone(),
                outcome: ModelAttemptOutcome::Failed,
            },
            ReducerAction::RecordProviderResponseRejection {
                attempt_id: attempt_id.clone(),
                rejection: ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 2,
                    limit_bytes: 1,
                },
            },
            ReducerAction::CommitAssistantItem {
                attempt_id: attempt_id.clone(),
                item: CommittedAssistantItem::new(
                    AssistantItemId::new("observed-body").unwrap(),
                    "body",
                )
                .unwrap(),
            },
            ReducerAction::RecordToolProposal {
                attempt_id: attempt_id.clone(),
                proposal: ToolProposal::new(
                    ToolCallId::new("observed-tool").unwrap(),
                    "fixture.tool",
                    "{}",
                )
                .unwrap(),
            },
        ];
        for observation in observations {
            let observed = apply(&state, observation.clone());
            let error = reduce(
                &observed,
                ReducerCommand {
                    expected_revision: observed.revision(),
                    action: ReducerAction::RecordProviderDispatchNotStartedAndFail {
                        attempt_id: attempt_id.clone(),
                        dispatch_not_started: ProviderDispatchNotStarted::new("", false).unwrap(),
                    },
                },
            )
            .unwrap_err();
            assert_eq!(
                error,
                ReducerError::ProviderDispatchNotStartedMismatch,
                "{observation:?}"
            );
        }
        let wrong_attempt = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::RecordProviderDispatchNotStartedAndFail {
                    attempt_id: ModelAttemptId::new("wrong-attempt").unwrap(),
                    dispatch_not_started: ProviderDispatchNotStarted::new("", false).unwrap(),
                },
            },
        )
        .unwrap_err();
        assert!(matches!(
            wrong_attempt,
            ReducerError::AttemptNotActive { .. }
        ));
    }

    fn authorized_interaction_state(
        operation: &str,
        principal_kind: ToolPrincipalKind,
        principal_id: &str,
        resources: Vec<String>,
    ) -> (SessionState, ToolIntent) {
        let turn_id = TurnId::new("turn").unwrap();
        let attempt_id = ModelAttemptId::new("attempt").unwrap();
        let tool_call_id = ToolCallId::new("call").unwrap();
        let effect_id = EffectId::new("effect").unwrap();
        let state = SessionState::new(SessionId::new("session").unwrap());
        let state = apply(&state, ReducerAction::StartTurn { turn_id });
        let state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordToolProposal {
                attempt_id: attempt_id.clone(),
                proposal: ToolProposal::new(
                    tool_call_id.clone(),
                    operation,
                    "{\"schema_version\":1}",
                )
                .unwrap(),
            },
        );
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(
                principal_kind,
                principal_id,
                WorkspaceId::new("workspace").unwrap(),
            )
            .unwrap(),
            operation,
            "{\"schema_version\":1}",
            resources,
            Vec::new(),
            vec![PlannedEffect::new(
                effect_id.clone(),
                EffectRecovery::SafeRetry,
            )],
        )
        .unwrap();
        let state = apply(
            &state,
            ReducerAction::RecordToolIntent {
                attempt_id: attempt_id.clone(),
                intent: intent.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::ResolveToolAuthorization {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                decision: AuthorizationDecision::Allowed,
            },
        );
        (state, intent)
    }

    fn interaction_state(operation: &str) -> (SessionState, ToolIntent) {
        let (state, intent) = authorized_interaction_state(
            operation,
            ToolPrincipalKind::Builtin,
            BUILTIN_TOOL_PRINCIPAL_ID_V1,
            Vec::new(),
        );
        let state = apply(
            &state,
            ReducerAction::PrepareToolEffect {
                attempt_id: ModelAttemptId::new("attempt").unwrap(),
                tool_call_id: ToolCallId::new("call").unwrap(),
                intent_digest: intent.digest().clone(),
                effect_id: EffectId::new("effect").unwrap(),
            },
        );
        (state, intent)
    }

    #[test]
    fn user_response_starts_and_records_the_effect_in_one_revision() {
        let (state, intent) = interaction_state(USER_ASK_OPERATION);
        let result = ToolResult::text(
            "the user answer",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let reduction = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::RecordUserInteractionResponse {
                    turn_id: TurnId::new("turn").unwrap(),
                    attempt_id: ModelAttemptId::new("attempt").unwrap(),
                    tool_call_id: ToolCallId::new("call").unwrap(),
                    intent_digest: intent.digest().clone(),
                    effect_id: EffectId::new("effect").unwrap(),
                    result: result.clone(),
                },
            },
        )
        .unwrap();

        assert_eq!(reduction.state.revision().0, state.revision().0 + 1);
        assert!(matches!(
            reduction.events.as_slice(),
            [
                ReducerEvent::ToolEffectExecutionStarted { .. },
                ReducerEvent::ToolEffectOutcomeRecorded {
                    outcome: EffectOutcome::Applied,
                    result: Some(recorded),
                    ..
                }
            ] if recorded == &result
        ));
        let call = &reduction.state.current_attempt().unwrap().tool_calls()[0];
        assert!(call.approval().is_none());
        assert_eq!(
            call.effect().unwrap().phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );
    }

    #[test]
    fn turn_guidance_acceptance_and_next_attempt_share_one_revision() {
        let turn_id = TurnId::new("guidance-turn").unwrap();
        let attempt_id = ModelAttemptId::new("guidance-attempt").unwrap();
        let state = SessionState::new(SessionId::new("guidance-session").unwrap());
        let state = apply(
            &state,
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::CommitAssistantItem {
                attempt_id: attempt_id.clone(),
                item: CommittedAssistantItem::new(
                    AssistantItemId::new("guidance-assistant").unwrap(),
                    "done",
                )
                .unwrap(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordProviderTerminalDetail {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordModelAttemptTerminal {
                attempt_id,
                outcome: ModelAttemptOutcome::Completed,
            },
        );
        let next_attempt_id = ModelAttemptId::new("guidance-next-attempt").unwrap();
        let reduction = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::AcceptTurnInputAndStartModelAttempt {
                    turn_id: turn_id.clone(),
                    attempt_id: next_attempt_id.clone(),
                },
            },
        )
        .unwrap();
        assert_eq!(reduction.state().revision().0, state.revision().0 + 1);
        assert!(matches!(
            reduction.events(),
            [ReducerEvent::TurnInputAccepted { turn_id: accepted },
                ReducerEvent::ModelAttemptStarted { attempt_id }]
                if accepted == &turn_id && attempt_id == &next_attempt_id
        ));
    }

    #[test]
    fn approval_free_operations_keep_the_effect_barrier() {
        for operation in [TASK_PLAN_OPERATION, USER_ASK_OPERATION] {
            let (state, intent) = interaction_state(operation);
            let reduction = reduce(
                &state,
                ReducerCommand {
                    expected_revision: state.revision(),
                    action: ReducerAction::StartToolEffect {
                        attempt_id: ModelAttemptId::new("attempt").unwrap(),
                        tool_call_id: ToolCallId::new("call").unwrap(),
                        intent_digest: intent.digest().clone(),
                        effect_id: EffectId::new("effect").unwrap(),
                    },
                },
            )
            .unwrap();
            assert!(matches!(
                reduction.events.as_slice(),
                [ReducerEvent::ToolEffectExecutionStarted { .. }]
            ));
        }
    }

    #[test]
    fn same_named_non_builtin_intent_still_requires_approval() {
        let (state, intent) = authorized_interaction_state(
            USER_ASK_OPERATION,
            ToolPrincipalKind::Mcp,
            "untrusted-mcp",
            vec!["workspace:.:write".to_owned()],
        );
        let error = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::PrepareToolEffect {
                    attempt_id: ModelAttemptId::new("attempt").unwrap(),
                    tool_call_id: ToolCallId::new("call").unwrap(),
                    intent_digest: intent.digest().clone(),
                    effect_id: EffectId::new("effect").unwrap(),
                },
            },
        )
        .unwrap_err();
        assert_eq!(error, ReducerError::ToolApprovalNotGranted);
    }

    #[test]
    fn interrupting_a_pending_user_question_records_before_start() {
        let (state, intent) = interaction_state(USER_ASK_OPERATION);
        let state = apply(&state, ReducerAction::RequestTurnInterrupt);
        let reduction = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::CommitToolOutcome {
                    attempt_id: ModelAttemptId::new("attempt").unwrap(),
                    tool_call_id: ToolCallId::new("call").unwrap(),
                    intent_digest: intent.digest().clone(),
                },
            },
        )
        .unwrap();
        assert!(matches!(
            reduction.events.as_slice(),
            [ReducerEvent::ToolOutcomeCommitted {
                outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::InterruptedBeforeStart,
                }),
                ..
            }]
        ));
    }

    #[test]
    fn rejected_tool_proposal_commits_a_nonexecuted_result_without_an_intent() {
        let turn_id = TurnId::new("rejection-turn").unwrap();
        let attempt_id = ModelAttemptId::new("rejection-attempt").unwrap();
        let tool_call_id = ToolCallId::new("rejection-call").unwrap();
        let proposal = ToolProposal::new(
            tool_call_id.clone(),
            "workspace.write",
            r#"{"path":"missing/file.py"}"#,
        )
        .unwrap();
        let state = SessionState::new(SessionId::new("rejection-session").unwrap());
        let state = apply(&state, ReducerAction::StartTurn { turn_id });
        let state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordToolProposal {
                attempt_id: attempt_id.clone(),
                proposal: proposal.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordProviderTerminalDetail {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            },
        );
        let state = apply(
            &state,
            ReducerAction::RecordModelAttemptTerminal {
                attempt_id: attempt_id.clone(),
                outcome: ModelAttemptOutcome::Completed,
            },
        );
        let message = "parent directory does not exist".to_owned();
        let reduction = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action: ReducerAction::CommitToolProposalRejection {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    message: message.clone(),
                },
            },
        )
        .unwrap();

        assert!(matches!(
            reduction.events.as_slice(),
            [ReducerEvent::ToolProposalRejected {
                attempt_id: event_attempt,
                tool_call_id: event_call,
                message: event_message,
            }] if event_attempt == &attempt_id
                && event_call == &tool_call_id
                && event_message == &message
        ));
        let call = &reduction.state.current_attempt().unwrap().tool_calls()[0];
        assert!(call.intent().is_none());
        assert!(call.effects().is_empty());
        assert_eq!(
            call.committed_outcome(),
            Some(&CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::ProposalRejected {
                    message: message.clone(),
                },
            }))
        );
        assert!(matches!(
            reduction.events()[0].durable_event(),
            Some(DurableEvent::ToolOutcomeCommitted(ToolOutcomeCommittedPayload {
                attempt_id: durable_attempt,
                tool_call_id: durable_call,
                outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::ProposalRejected {
                        message: durable_message,
                    },
                }),
            })) if durable_attempt == attempt_id
                && durable_call == tool_call_id
                && durable_message == message
        ));
    }
}
