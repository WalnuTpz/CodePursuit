use codepursuit_core::{
    AssistantContinuation, AuthorizationDecision, CasBlobReferenceV1, CasSensitivity,
    CommittedAssistantItem, ContextCompactionRejection, ContextSummary, EffectRecovery,
    ExpectedWorkspaceBaseV1, IdempotencyKey, InputAttachment, InputAttachmentPath,
    InputImageCropV1, InputImageFitV1, InputImageOrigin, InputImageTransformV1, IntentDigest,
    ManagedMutationConflictReason, ManagedMutationOperation, ManagedMutationRecordV1,
    ManagedMutationRecoveryReason, ModelAttemptOutcome, ObservedAssistantItem,
    ObservedAssistantItemMetadata, PlannedEffect, PlatformFileIdentityV1,
    ProviderContinuationCheckpoint, ProviderContinuationInput, ProviderContinuationOffer,
    ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderDispatchNotStarted,
    ProviderFailureClass, ProviderModelIdentity, ProviderOutputObservation,
    ProviderOutputObservationMetadata, ProviderRequestModels, ProviderRetryAdvice,
    ProviderServiceTier, ProviderSpeed, ProviderTerminal, ProviderTerminalCause, ProviderUsage,
    ReducerEvent, ResponseRejection, SafeProviderError, SemanticLedgerEntry, Sha256Digest,
    ToolIntent, ToolIntentBindingV1, ToolPrincipal, ToolPrincipalKind, ToolProposal,
    TurnInputSource, UsageFinality, UsageSource, WorkspaceRelativePathV1,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CanonicalToolOutcome, ContextEpoch,
    EffectDisposition, EffectId, EffectNotExecuted, EffectNotExecutedReason, EffectOutcome,
    EffectToolOutcome, EffectsToolOutcome, LocalShellOutcomeCommittedPayload,
    LocalShellStartedPayload, ModelAttemptId, NotExecutedToolOutcome,
    ReviewOutcomeCommittedPayload, ReviewStartedPayload, SessionId, ToolCallId,
    ToolNotExecutedReason, ToolResult, TurnFailureReason, TurnId, WorkspaceId, WorkspaceMutationId,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::error::Error;
use std::fmt;

pub(crate) type ProposalMap = HashMap<(ModelAttemptId, ToolCallId), ToolProposal>;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredTurnInputSource {
    #[default]
    User,
    Goal,
}

impl From<TurnInputSource> for StoredTurnInputSource {
    fn from(source: TurnInputSource) -> Self {
        match source {
            TurnInputSource::User => Self::User,
            TurnInputSource::Goal => Self::Goal,
        }
    }
}

impl From<StoredTurnInputSource> for TurnInputSource {
    fn from(source: StoredTurnInputSource) -> Self {
        match source {
            StoredTurnInputSource::User => Self::User,
            StoredTurnInputSource::Goal => Self::Goal,
        }
    }
}

fn is_user_input_source(source: &StoredTurnInputSource) -> bool {
    matches!(source, StoredTurnInputSource::User)
}

#[derive(Debug)]
pub(crate) struct RecoveryCodecError {
    detail: String,
}

impl RecoveryCodecError {
    fn invalid(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for RecoveryCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.detail)
    }
}

impl Error for RecoveryCodecError {}

impl From<serde_json::Error> for RecoveryCodecError {
    fn from(error: serde_json::Error) -> Self {
        Self::invalid(error.to_string())
    }
}

fn deserialize_present_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

// Serde's type errors can include the original private string.
fn deserialize_private_field<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer)
        .map(Some)
        .map_err(|_| serde::de::Error::custom("invalid private assistant continuation"))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAssistantContinuationV1 {
    value: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_private_field"
    )]
    origin: Option<StoredAssistantOriginV1>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAssistantOriginV1 {
    connection_sha256: String,
    model: String,
}

impl fmt::Debug for StoredAssistantContinuationV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredAssistantContinuationV1")
            .field("bytes", &self.value.len())
            .finish()
    }
}

impl From<&AssistantContinuation> for StoredAssistantContinuationV1 {
    fn from(value: &AssistantContinuation) -> Self {
        Self {
            value: value.as_str().to_owned(),
            origin: value
                .origin()
                .map(|(connection, model)| StoredAssistantOriginV1 {
                    connection_sha256: Sha256Digest::from_bytes(*connection).to_lower_hex(),
                    model: model.as_str().to_owned(),
                }),
        }
    }
}

impl StoredAssistantContinuationV1 {
    fn decode(self) -> Result<AssistantContinuation, RecoveryCodecError> {
        let continuation = AssistantContinuation::new(self.value);
        let Some(origin) = self.origin else {
            return Ok(continuation);
        };
        let connection = Sha256Digest::from_lower_hex(&origin.connection_sha256).map_err(|_| {
            RecoveryCodecError::invalid("invalid assistant continuation connection digest")
        })?;
        let model = ProviderModelIdentity::new(origin.model)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?;
        Ok(continuation.with_origin(*connection.as_bytes(), model))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct StoredProviderContinuationValueV1(String);

impl fmt::Debug for StoredProviderContinuationValueV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredProviderContinuationValueV1")
            .field("bytes", &self.0.len())
            .finish()
    }
}

impl From<&ProviderContinuationInput> for StoredProviderContinuationValueV1 {
    fn from(value: &ProviderContinuationInput) -> Self {
        Self(value.as_str().to_owned())
    }
}

impl From<&ProviderContinuationCheckpoint> for StoredProviderContinuationValueV1 {
    fn from(value: &ProviderContinuationCheckpoint) -> Self {
        Self(value.as_str().to_owned())
    }
}

fn deserialize_required_continuation_input<'de, D>(
    deserializer: D,
) -> Result<Option<StoredProviderContinuationValueV1>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<StoredProviderContinuationValueV1>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderContinuationOfferV1 {
    #[serde(deserialize_with = "deserialize_required_continuation_input")]
    original_input: Option<StoredProviderContinuationValueV1>,
    checkpoint: StoredProviderContinuationValueV1,
}

impl From<&ProviderContinuationOffer> for StoredProviderContinuationOfferV1 {
    fn from(value: &ProviderContinuationOffer) -> Self {
        Self {
            original_input: value.original_input.as_ref().map(Into::into),
            checkpoint: (&value.checkpoint).into(),
        }
    }
}

impl StoredProviderContinuationOfferV1 {
    fn decode(self) -> Result<ProviderContinuationOffer, RecoveryCodecError> {
        Ok(ProviderContinuationOffer {
            original_input: self
                .original_input
                .map(|value| ProviderContinuationInput::new(value.0))
                .transpose()
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
            checkpoint: ProviderContinuationCheckpoint::new(self.checkpoint.0)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredAttemptOutcomeV1 {
    Completed,
    Incomplete,
    Refused,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl From<ModelAttemptOutcome> for StoredAttemptOutcomeV1 {
    fn from(outcome: ModelAttemptOutcome) -> Self {
        match outcome {
            ModelAttemptOutcome::Completed => Self::Completed,
            ModelAttemptOutcome::Incomplete => Self::Incomplete,
            ModelAttemptOutcome::Refused => Self::Refused,
            ModelAttemptOutcome::Failed => Self::Failed,
            ModelAttemptOutcome::Cancelled => Self::Cancelled,
            ModelAttemptOutcome::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

impl From<StoredAttemptOutcomeV1> for ModelAttemptOutcome {
    fn from(outcome: StoredAttemptOutcomeV1) -> Self {
        match outcome {
            StoredAttemptOutcomeV1::Completed => Self::Completed,
            StoredAttemptOutcomeV1::Incomplete => Self::Incomplete,
            StoredAttemptOutcomeV1::Refused => Self::Refused,
            StoredAttemptOutcomeV1::Failed => Self::Failed,
            StoredAttemptOutcomeV1::Cancelled => Self::Cancelled,
            StoredAttemptOutcomeV1::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredAuthorizationDecisionV1 {
    Allowed,
    Denied,
}

impl From<AuthorizationDecision> for StoredAuthorizationDecisionV1 {
    fn from(decision: AuthorizationDecision) -> Self {
        match decision {
            AuthorizationDecision::Allowed => Self::Allowed,
            AuthorizationDecision::Denied => Self::Denied,
        }
    }
}

impl From<StoredAuthorizationDecisionV1> for AuthorizationDecision {
    fn from(decision: StoredAuthorizationDecisionV1) -> Self {
        match decision {
            StoredAuthorizationDecisionV1::Allowed => Self::Allowed,
            StoredAuthorizationDecisionV1::Denied => Self::Denied,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredApprovalDecisionV1 {
    AllowOnce,
    Deny,
    StandingGrant,
}

impl From<ApprovalDecision> for StoredApprovalDecisionV1 {
    fn from(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::AllowOnce => Self::AllowOnce,
            ApprovalDecision::Deny => Self::Deny,
            ApprovalDecision::StandingGrant => Self::StandingGrant,
        }
    }
}

impl From<StoredApprovalDecisionV1> for ApprovalDecision {
    fn from(decision: StoredApprovalDecisionV1) -> Self {
        match decision {
            StoredApprovalDecisionV1::AllowOnce => Self::AllowOnce,
            StoredApprovalDecisionV1::Deny => Self::Deny,
            StoredApprovalDecisionV1::StandingGrant => Self::StandingGrant,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredEffectOutcomeV1 {
    Applied,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
}

impl From<EffectOutcome> for StoredEffectOutcomeV1 {
    fn from(outcome: EffectOutcome) -> Self {
        match outcome {
            EffectOutcome::Applied => Self::Applied,
            EffectOutcome::Cancelled => Self::Cancelled,
            EffectOutcome::TimedOut => Self::TimedOut,
            EffectOutcome::Failed => Self::Failed,
            EffectOutcome::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

impl From<StoredEffectOutcomeV1> for EffectOutcome {
    fn from(outcome: StoredEffectOutcomeV1) -> Self {
        match outcome {
            StoredEffectOutcomeV1::Applied => Self::Applied,
            StoredEffectOutcomeV1::Cancelled => Self::Cancelled,
            StoredEffectOutcomeV1::TimedOut => Self::TimedOut,
            StoredEffectOutcomeV1::Failed => Self::Failed,
            StoredEffectOutcomeV1::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

fn deserialize_required_tool_result<'de, D>(deserializer: D) -> Result<Option<ToolResult>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<ToolResult>::deserialize(deserializer)
}

fn deserialize_required_permissions<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<u32>::deserialize(deserializer)
}

fn deserialize_required_move_destination<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

fn deserialize_required_rejection_note<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredEffectNotExecutedReasonV1 {
    InterruptedBeforeStart,
    PriorEffectDidNotApply,
}

impl From<EffectNotExecutedReason> for StoredEffectNotExecutedReasonV1 {
    fn from(reason: EffectNotExecutedReason) -> Self {
        match reason {
            EffectNotExecutedReason::InterruptedBeforeStart => Self::InterruptedBeforeStart,
            EffectNotExecutedReason::PriorEffectDidNotApply => Self::PriorEffectDidNotApply,
        }
    }
}

impl From<StoredEffectNotExecutedReasonV1> for EffectNotExecutedReason {
    fn from(reason: StoredEffectNotExecutedReasonV1) -> Self {
        match reason {
            StoredEffectNotExecutedReasonV1::InterruptedBeforeStart => Self::InterruptedBeforeStart,
            StoredEffectNotExecutedReasonV1::PriorEffectDidNotApply => Self::PriorEffectDidNotApply,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum StoredToolNotExecutedReasonV1 {
    AuthorizationDenied,
    ApprovalDenied,
    InterruptedBeforeStart,
    ProposalRejected { message: String },
}

impl From<ToolNotExecutedReason> for StoredToolNotExecutedReasonV1 {
    fn from(reason: ToolNotExecutedReason) -> Self {
        match reason {
            ToolNotExecutedReason::AuthorizationDenied => Self::AuthorizationDenied,
            ToolNotExecutedReason::ApprovalDenied => Self::ApprovalDenied,
            ToolNotExecutedReason::InterruptedBeforeStart => Self::InterruptedBeforeStart,
            ToolNotExecutedReason::ProposalRejected { message } => {
                Self::ProposalRejected { message }
            }
        }
    }
}

impl From<StoredToolNotExecutedReasonV1> for ToolNotExecutedReason {
    fn from(reason: StoredToolNotExecutedReasonV1) -> Self {
        match reason {
            StoredToolNotExecutedReasonV1::AuthorizationDenied => Self::AuthorizationDenied,
            StoredToolNotExecutedReasonV1::ApprovalDenied => Self::ApprovalDenied,
            StoredToolNotExecutedReasonV1::InterruptedBeforeStart => Self::InterruptedBeforeStart,
            StoredToolNotExecutedReasonV1::ProposalRejected { message } => {
                Self::ProposalRejected { message }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
enum StoredEffectDispositionV1 {
    Observed {
        effect_id: EffectId,
        outcome: StoredEffectOutcomeV1,
        #[serde(deserialize_with = "deserialize_required_tool_result")]
        result: Option<ToolResult>,
    },
    NotExecuted {
        effect_id: EffectId,
        reason: StoredEffectNotExecutedReasonV1,
    },
}

impl From<&EffectDisposition> for StoredEffectDispositionV1 {
    fn from(disposition: &EffectDisposition) -> Self {
        match disposition {
            EffectDisposition::Observed(outcome) => Self::Observed {
                effect_id: outcome.effect_id.clone(),
                outcome: outcome.outcome.into(),
                result: outcome.result.clone(),
            },
            EffectDisposition::NotExecuted(outcome) => Self::NotExecuted {
                effect_id: outcome.effect_id.clone(),
                reason: outcome.reason.into(),
            },
        }
    }
}

impl StoredEffectDispositionV1 {
    fn decode(self) -> EffectDisposition {
        match self {
            Self::Observed {
                effect_id,
                outcome,
                result,
            } => EffectDisposition::Observed(EffectToolOutcome {
                effect_id,
                outcome: outcome.into(),
                result,
            }),
            Self::NotExecuted { effect_id, reason } => {
                EffectDisposition::NotExecuted(EffectNotExecuted {
                    effect_id,
                    reason: reason.into(),
                })
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
enum StoredCanonicalToolOutcomeV1 {
    Effect {
        effect_id: EffectId,
        outcome: StoredEffectOutcomeV1,
        #[serde(deserialize_with = "deserialize_required_tool_result")]
        result: Option<ToolResult>,
    },
    Effects {
        effects: Vec<StoredEffectDispositionV1>,
    },
    NotExecuted {
        reason: StoredToolNotExecutedReasonV1,
    },
}

impl From<&CanonicalToolOutcome> for StoredCanonicalToolOutcomeV1 {
    fn from(outcome: &CanonicalToolOutcome) -> Self {
        match outcome {
            CanonicalToolOutcome::Effect(outcome) => Self::Effect {
                effect_id: outcome.effect_id.clone(),
                outcome: outcome.outcome.into(),
                result: outcome.result.clone(),
            },
            CanonicalToolOutcome::Effects(outcome) => Self::Effects {
                effects: outcome.effects().iter().map(Into::into).collect(),
            },
            CanonicalToolOutcome::NotExecuted(outcome) => Self::NotExecuted {
                reason: outcome.reason.clone().into(),
            },
        }
    }
}

impl StoredCanonicalToolOutcomeV1 {
    fn decode(self) -> Result<CanonicalToolOutcome, RecoveryCodecError> {
        match self {
            Self::Effect {
                effect_id,
                outcome,
                result,
            } => Ok(CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id,
                outcome: outcome.into(),
                result,
            })),
            Self::Effects { effects } => EffectsToolOutcome::new(
                effects
                    .into_iter()
                    .map(StoredEffectDispositionV1::decode)
                    .collect(),
            )
            .map(CanonicalToolOutcome::Effects)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string())),
            Self::NotExecuted { reason } => {
                Ok(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: reason.into(),
                }))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
enum StoredEffectRecoveryV1 {
    SafeRetry,
    RetryWithIdempotencyKey { key: String },
    ReconcileBeforeRetry,
    ManualRecovery,
}

impl From<&EffectRecovery> for StoredEffectRecoveryV1 {
    fn from(recovery: &EffectRecovery) -> Self {
        match recovery {
            EffectRecovery::SafeRetry => Self::SafeRetry,
            EffectRecovery::RetryWithIdempotencyKey(key) => Self::RetryWithIdempotencyKey {
                key: key.as_str().to_owned(),
            },
            EffectRecovery::ReconcileBeforeRetry => Self::ReconcileBeforeRetry,
            EffectRecovery::ManualRecovery => Self::ManualRecovery,
        }
    }
}

impl StoredEffectRecoveryV1 {
    fn decode(self) -> Result<EffectRecovery, RecoveryCodecError> {
        match self {
            Self::SafeRetry => Ok(EffectRecovery::SafeRetry),
            Self::RetryWithIdempotencyKey { key } => IdempotencyKey::new(key)
                .map(EffectRecovery::RetryWithIdempotencyKey)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string())),
            Self::ReconcileBeforeRetry => Ok(EffectRecovery::ReconcileBeforeRetry),
            Self::ManualRecovery => Ok(EffectRecovery::ManualRecovery),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredPlannedEffectV1 {
    effect_id: EffectId,
    recovery: StoredEffectRecoveryV1,
}

impl From<&PlannedEffect> for StoredPlannedEffectV1 {
    fn from(effect: &PlannedEffect) -> Self {
        Self {
            effect_id: effect.effect_id().clone(),
            recovery: effect.recovery().into(),
        }
    }
}

impl StoredPlannedEffectV1 {
    fn decode(self) -> Result<PlannedEffect, RecoveryCodecError> {
        Ok(PlannedEffect::new(self.effect_id, self.recovery.decode()?))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRequestRuleDigest {
    directory: Option<String>,
    digest: [u8; 32],
}

impl From<&codepursuit_core::RequestRuleDigest> for StoredRequestRuleDigest {
    fn from(rule: &codepursuit_core::RequestRuleDigest) -> Self {
        Self {
            directory: rule.directory.as_ref().map(|path| path.as_str().to_owned()),
            digest: rule.digest,
        }
    }
}

impl StoredRequestRuleDigest {
    fn restore(self) -> Result<codepursuit_core::RequestRuleDigest, RecoveryCodecError> {
        Ok(codepursuit_core::RequestRuleDigest {
            directory: self
                .directory
                .map(WorkspaceRelativePathV1::new)
                .transpose()
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
            digest: self.digest,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredToolProposalV1 {
    tool_call_id: ToolCallId,
    name: String,
    finalized_arguments: String,
}

impl From<&ToolProposal> for StoredToolProposalV1 {
    fn from(proposal: &ToolProposal) -> Self {
        Self {
            tool_call_id: proposal.tool_call_id().clone(),
            name: proposal.name().to_owned(),
            finalized_arguments: proposal.finalized_arguments().to_owned(),
        }
    }
}

impl StoredToolProposalV1 {
    fn decode(self) -> Result<ToolProposal, RecoveryCodecError> {
        ToolProposal::new(self.tool_call_id, self.name, self.finalized_arguments)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredToolIntentV1 {
    tool_call_id: ToolCallId,
    digest: String,
    principal: StoredToolPrincipalV1,
    normalized_operation: String,
    normalized_arguments: String,
    resources: Vec<String>,
    egress_destinations: Vec<String>,
    effects: Vec<StoredPlannedEffectV1>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredToolPrincipalKindV1 {
    Builtin,
    Skill,
    Hook,
    Mcp,
    Lsp,
    RuntimeSubagent,
}

impl From<ToolPrincipalKind> for StoredToolPrincipalKindV1 {
    fn from(kind: ToolPrincipalKind) -> Self {
        match kind {
            ToolPrincipalKind::Builtin => Self::Builtin,
            ToolPrincipalKind::Skill => Self::Skill,
            ToolPrincipalKind::Hook => Self::Hook,
            ToolPrincipalKind::Mcp => Self::Mcp,
            ToolPrincipalKind::Lsp => Self::Lsp,
            ToolPrincipalKind::RuntimeSubagent => Self::RuntimeSubagent,
        }
    }
}

impl From<StoredToolPrincipalKindV1> for ToolPrincipalKind {
    fn from(kind: StoredToolPrincipalKindV1) -> Self {
        match kind {
            StoredToolPrincipalKindV1::Builtin => Self::Builtin,
            StoredToolPrincipalKindV1::Skill => Self::Skill,
            StoredToolPrincipalKindV1::Hook => Self::Hook,
            StoredToolPrincipalKindV1::Mcp => Self::Mcp,
            StoredToolPrincipalKindV1::Lsp => Self::Lsp,
            StoredToolPrincipalKindV1::RuntimeSubagent => Self::RuntimeSubagent,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredToolPrincipalV1 {
    kind: StoredToolPrincipalKindV1,
    id: String,
    workspace_id: WorkspaceId,
}

impl From<&ToolPrincipal> for StoredToolPrincipalV1 {
    fn from(principal: &ToolPrincipal) -> Self {
        Self {
            kind: principal.kind().into(),
            id: principal.id().to_owned(),
            workspace_id: principal.workspace_id().clone(),
        }
    }
}

impl StoredToolPrincipalV1 {
    fn decode(self) -> Result<ToolPrincipal, RecoveryCodecError> {
        ToolPrincipal::new(self.kind.into(), self.id, self.workspace_id)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredCasSensitivityV2 {
    Public,
    Workspace,
    Sensitive,
}

impl From<CasSensitivity> for StoredCasSensitivityV2 {
    fn from(value: CasSensitivity) -> Self {
        match value {
            CasSensitivity::Public => Self::Public,
            CasSensitivity::Workspace => Self::Workspace,
            CasSensitivity::Sensitive => Self::Sensitive,
        }
    }
}

impl From<StoredCasSensitivityV2> for CasSensitivity {
    fn from(value: StoredCasSensitivityV2) -> Self {
        match value {
            StoredCasSensitivityV2::Public => Self::Public,
            StoredCasSensitivityV2::Workspace => Self::Workspace,
            StoredCasSensitivityV2::Sensitive => Self::Sensitive,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCasBlobReferenceV2 {
    digest_sha256: String,
    size_bytes: u64,
    media_type: String,
    sensitivity: StoredCasSensitivityV2,
}

impl From<&CasBlobReferenceV1> for StoredCasBlobReferenceV2 {
    fn from(value: &CasBlobReferenceV1) -> Self {
        Self {
            digest_sha256: value.digest().to_lower_hex(),
            size_bytes: value.size_bytes(),
            media_type: value.media_type().to_owned(),
            sensitivity: value.sensitivity().into(),
        }
    }
}

impl StoredCasBlobReferenceV2 {
    pub(crate) fn decode(self) -> Result<CasBlobReferenceV1, RecoveryCodecError> {
        CasBlobReferenceV1::new(
            Sha256Digest::from_lower_hex(&self.digest_sha256)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
            self.size_bytes,
            self.media_type,
            self.sensitivity.into(),
        )
        .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredInputAttachmentV1 {
    path: String,
    line_range: Option<StoredInputAttachmentLineRangeV1>,
    blob: StoredCasBlobReferenceV2,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_origin: Option<StoredInputImageOriginV1>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StoredInputImageOriginV1 {
    PngV1 {
        original_blob: StoredCasBlobReferenceV2,
        original_width: u32,
        original_height: u32,
        transform: Option<StoredInputImageTransformV1>,
        result_width: u32,
        result_height: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredInputImageTransformV1 {
    crop: Option<StoredInputImageCropV1>,
    fit: Option<StoredInputImageFitV1>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredInputImageCropV1 {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredInputImageFitV1 {
    max_width: u32,
    max_height: u32,
}

impl From<&InputImageOrigin> for StoredInputImageOriginV1 {
    fn from(value: &InputImageOrigin) -> Self {
        Self::PngV1 {
            original_blob: (&value.original_blob).into(),
            original_width: value.original_width,
            original_height: value.original_height,
            transform: value
                .transform
                .map(|transform| StoredInputImageTransformV1 {
                    crop: transform.crop.map(|crop| StoredInputImageCropV1 {
                        x: crop.x,
                        y: crop.y,
                        width: crop.width,
                        height: crop.height,
                    }),
                    fit: transform.fit.map(|fit| StoredInputImageFitV1 {
                        max_width: fit.max_width,
                        max_height: fit.max_height,
                    }),
                }),
            result_width: value.result_width,
            result_height: value.result_height,
        }
    }
}

impl StoredInputImageOriginV1 {
    pub(crate) fn decode(self) -> Result<InputImageOrigin, RecoveryCodecError> {
        let Self::PngV1 {
            original_blob,
            original_width,
            original_height,
            transform,
            result_width,
            result_height,
        } = self;
        Ok(InputImageOrigin {
            original_blob: original_blob.decode()?,
            original_width,
            original_height,
            transform: transform.map(|transform| InputImageTransformV1 {
                crop: transform.crop.map(|crop| InputImageCropV1 {
                    x: crop.x,
                    y: crop.y,
                    width: crop.width,
                    height: crop.height,
                }),
                fit: transform.fit.map(|fit| InputImageFitV1 {
                    max_width: fit.max_width,
                    max_height: fit.max_height,
                }),
            }),
            result_width,
            result_height,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredInputAttachmentLineRangeV1 {
    start: u32,
    end: u32,
}

impl From<&InputAttachment> for StoredInputAttachmentV1 {
    fn from(value: &InputAttachment) -> Self {
        Self {
            path: value.path().as_str().to_owned(),
            line_range: value
                .line_range()
                .map(|range| StoredInputAttachmentLineRangeV1 {
                    start: range.start(),
                    end: range.end(),
                }),
            blob: value.blob().into(),
            image_origin: value.image_origin().map(Into::into),
        }
    }
}

impl StoredInputAttachmentV1 {
    fn decode(self) -> Result<InputAttachment, RecoveryCodecError> {
        let path = InputAttachmentPath::new(self.path)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?;
        let line_range = self
            .line_range
            .map(|range| {
                codepursuit_core::InputAttachmentLineRange::new(range.start, range.end).ok_or_else(
                    || RecoveryCodecError::invalid("invalid stored attachment line range"),
                )
            })
            .transpose()?;
        let blob = self.blob.decode()?;
        if let Some(origin) = self.image_origin {
            if line_range.is_some() {
                return Err(RecoveryCodecError::invalid(
                    "fixed image attachment cannot have a line range",
                ));
            }
            return InputAttachment::new_fixed_image(path, blob, origin.decode()?)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()));
        }
        InputAttachment::new_with_range(path, line_range, blob)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

pub(crate) fn encode_stored_input_attachments_v1(
    attachments: &[InputAttachment],
) -> Result<serde_json::Value, RecoveryCodecError> {
    let stored = attachments
        .iter()
        .map(StoredInputAttachmentV1::from)
        .collect::<Vec<_>>();
    serde_json::to_value(stored).map_err(Into::into)
}

pub(crate) fn decode_stored_input_attachments_v1(
    value: serde_json::Value,
) -> Result<Vec<InputAttachment>, RecoveryCodecError> {
    serde_json::from_value::<Vec<StoredInputAttachmentV1>>(value)?
        .into_iter()
        .map(StoredInputAttachmentV1::decode)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
enum StoredExpectedWorkspaceBaseV2 {
    Absent,
    Existing {
        platform_identity_hex: String,
        content: StoredCasBlobReferenceV2,
    },
}

impl From<&ExpectedWorkspaceBaseV1> for StoredExpectedWorkspaceBaseV2 {
    fn from(value: &ExpectedWorkspaceBaseV1) -> Self {
        match value {
            ExpectedWorkspaceBaseV1::Absent => Self::Absent,
            ExpectedWorkspaceBaseV1::Existing { identity, content } => Self::Existing {
                platform_identity_hex: lower_hex(identity.as_bytes()),
                content: content.into(),
            },
        }
    }
}

impl StoredExpectedWorkspaceBaseV2 {
    fn decode(self) -> Result<ExpectedWorkspaceBaseV1, RecoveryCodecError> {
        match self {
            Self::Absent => Ok(ExpectedWorkspaceBaseV1::Absent),
            Self::Existing {
                platform_identity_hex,
                content,
            } => Ok(ExpectedWorkspaceBaseV1::Existing {
                identity: PlatformFileIdentityV1::new(parse_lower_hex(&platform_identity_hex)?)
                    .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
                content: content.decode()?,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredManagedMutationOperationV3 {
    Create,
    Replace,
    Delete,
    Move,
}

impl From<ManagedMutationOperation> for StoredManagedMutationOperationV3 {
    fn from(value: ManagedMutationOperation) -> Self {
        match value {
            ManagedMutationOperation::Create => Self::Create,
            ManagedMutationOperation::Replace => Self::Replace,
            ManagedMutationOperation::Delete => Self::Delete,
            ManagedMutationOperation::Move => Self::Move,
        }
    }
}

impl From<StoredManagedMutationOperationV3> for ManagedMutationOperation {
    fn from(value: StoredManagedMutationOperationV3) -> Self {
        match value {
            StoredManagedMutationOperationV3::Create => Self::Create,
            StoredManagedMutationOperationV3::Replace => Self::Replace,
            StoredManagedMutationOperationV3::Delete => Self::Delete,
            StoredManagedMutationOperationV3::Move => Self::Move,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredToolIntentBindingV2 {
    session_id: SessionId,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    tool_call_id: ToolCallId,
    intent_digest: String,
    effect_id: EffectId,
}

impl From<&ToolIntentBindingV1> for StoredToolIntentBindingV2 {
    fn from(value: &ToolIntentBindingV1) -> Self {
        Self {
            session_id: value.session_id().clone(),
            turn_id: value.turn_id().clone(),
            attempt_id: value.attempt_id().clone(),
            tool_call_id: value.tool_call_id().clone(),
            intent_digest: value.intent_digest().as_str().to_owned(),
            effect_id: value.effect_id().clone(),
        }
    }
}

impl StoredToolIntentBindingV2 {
    fn decode(self) -> Result<ToolIntentBindingV1, RecoveryCodecError> {
        Ok(ToolIntentBindingV1::new(
            self.session_id,
            self.turn_id,
            self.attempt_id,
            self.tool_call_id,
            IntentDigest::new(self.intent_digest)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
            self.effect_id,
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredManagedMutationRecordV3 {
    mutation_id: WorkspaceMutationId,
    workspace_id: WorkspaceId,
    relative_target: String,
    operation: StoredManagedMutationOperationV3,
    expected_base: StoredExpectedWorkspaceBaseV2,
    proposed: Option<StoredCasBlobReferenceV2>,
    #[serde(deserialize_with = "deserialize_required_permissions")]
    proposed_permissions: Option<u32>,
    backup: Option<StoredCasBlobReferenceV2>,
    #[serde(deserialize_with = "deserialize_required_move_destination")]
    move_destination: Option<String>,
    tool_intent: StoredToolIntentBindingV2,
}

impl From<&ManagedMutationRecordV1> for StoredManagedMutationRecordV3 {
    fn from(value: &ManagedMutationRecordV1) -> Self {
        Self {
            mutation_id: value.mutation_id().clone(),
            workspace_id: value.workspace_id().clone(),
            relative_target: value.relative_target().as_str().to_owned(),
            operation: value.operation().into(),
            expected_base: value.expected_base().into(),
            proposed: value.proposed().map(Into::into),
            proposed_permissions: value.proposed_permissions(),
            backup: value.backup().map(Into::into),
            move_destination: value
                .move_destination()
                .map(|destination| destination.as_str().to_owned()),
            tool_intent: value.tool_intent().into(),
        }
    }
}

impl StoredManagedMutationRecordV3 {
    fn decode(self) -> Result<ManagedMutationRecordV1, RecoveryCodecError> {
        let mutation_id = self.mutation_id;
        let workspace_id = self.workspace_id;
        let relative_target = WorkspaceRelativePathV1::new(self.relative_target)
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?;
        let operation: ManagedMutationOperation = self.operation.into();
        let expected_base = self.expected_base.decode()?;
        let proposed = self
            .proposed
            .map(StoredCasBlobReferenceV2::decode)
            .transpose()?;
        let backup = self
            .backup
            .map(StoredCasBlobReferenceV2::decode)
            .transpose()?;
        let move_destination = self
            .move_destination
            .map(WorkspaceRelativePathV1::new)
            .transpose()
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?;
        let record = match (operation, move_destination) {
            (ManagedMutationOperation::Move, Some(destination)) => {
                if proposed.is_some() {
                    return Err(RecoveryCodecError::invalid(
                        "Move mutation cannot contain proposed content",
                    ));
                }
                let backup = backup.ok_or_else(|| {
                    RecoveryCodecError::invalid("Move mutation requires a source backup")
                })?;
                ManagedMutationRecordV1::new_move(
                    mutation_id,
                    workspace_id,
                    relative_target,
                    destination,
                    expected_base,
                    backup,
                    self.tool_intent.decode()?,
                )
            }
            (ManagedMutationOperation::Move, None) => {
                return Err(RecoveryCodecError::invalid(
                    "Move mutation is missing its destination",
                ));
            }
            (_, Some(_)) => {
                return Err(RecoveryCodecError::invalid(
                    "non-Move mutation contains a Move destination",
                ));
            }
            (operation, None) => ManagedMutationRecordV1::new(
                mutation_id,
                workspace_id,
                relative_target,
                operation,
                expected_base,
                proposed,
                backup,
                self.tool_intent.decode()?,
            ),
        }
        .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?;
        match self.proposed_permissions {
            Some(permissions) => record
                .with_proposed_permissions(permissions)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string())),
            None => Ok(record),
        }
    }
}

fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn parse_lower_hex(value: &str) -> Result<Vec<u8>, RecoveryCodecError> {
    if value.is_empty()
        || !value.len().is_multiple_of(2)
        || value
            .bytes()
            .any(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(RecoveryCodecError::invalid(
            "platform identity must be non-empty lowercase hexadecimal",
        ));
    }
    Ok(value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let nibble = |byte| match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => unreachable!("validated hexadecimal digit"),
            };
            (nibble(pair[0]) << 4) | nibble(pair[1])
        })
        .collect())
}

impl From<&ToolIntent> for StoredToolIntentV1 {
    fn from(intent: &ToolIntent) -> Self {
        Self {
            tool_call_id: intent.tool_call_id().clone(),
            digest: intent.digest().as_str().to_owned(),
            principal: intent.principal().into(),
            normalized_operation: intent.normalized_operation().to_owned(),
            normalized_arguments: intent.normalized_arguments().to_owned(),
            resources: intent.resources().to_vec(),
            egress_destinations: intent.egress_destinations().to_vec(),
            effects: intent.effects().iter().map(Into::into).collect(),
        }
    }
}

impl StoredToolIntentV1 {
    fn decode(self) -> Result<ToolIntent, RecoveryCodecError> {
        let persisted_digest = self.digest;
        let effects = self
            .effects
            .into_iter()
            .map(StoredPlannedEffectV1::decode)
            .collect::<Result<Vec<_>, _>>()?;
        let intent = ToolIntent::new(
            self.tool_call_id,
            self.principal.decode()?,
            self.normalized_operation,
            self.normalized_arguments,
            self.resources,
            self.egress_destinations,
            effects,
        )
        .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?;
        if intent.digest().as_str() != persisted_digest {
            return Err(RecoveryCodecError::invalid(
                "persisted ToolIntent digest is not canonical",
            ));
        }
        Ok(intent)
    }
}

// Require named fields. A positional array would let the two model identities
// be interchanged, and Serde type errors can echo private provider text.
fn deserialize_model_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ModelObject<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ModelObject<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a request model object")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer
        .deserialize_map(ModelObject::<T>(std::marker::PhantomData))
        .map_err(|_| serde::de::Error::custom("invalid private request models"))
}

fn deserialize_present_models<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserialize_model_object(deserializer).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRequestModelsV1 {
    requested: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_string"
    )]
    reported: Option<String>,
}

impl fmt::Debug for StoredRequestModelsV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredRequestModelsV1")
            .finish_non_exhaustive()
    }
}

impl From<&ProviderRequestModels> for StoredRequestModelsV1 {
    fn from(models: &ProviderRequestModels) -> Self {
        Self {
            requested: models.requested().as_str().to_owned(),
            reported: models.reported().map(|model| model.as_str().to_owned()),
        }
    }
}

impl StoredRequestModelsV1 {
    fn decode(self) -> Result<ProviderRequestModels, RecoveryCodecError> {
        let decode_model = |model: String| {
            ProviderModelIdentity::new(model)
                .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
        };
        Ok(ProviderRequestModels::new(
            decode_model(self.requested)?,
            self.reported.map(decode_model).transpose()?,
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSummaryRequestV1 {
    attempt_id: ModelAttemptId,
    #[serde(deserialize_with = "deserialize_model_object")]
    models: StoredRequestModelsV1,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredContextSummaryV1 {
    context_epoch: u64,
    covered_ledger_entries: u64,
    text: String,
    usage: Vec<StoredProviderUsageV4>,
    elapsed_millis: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<StoredProviderDiagnosticV4>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_models"
    )]
    request_models: Option<StoredSummaryRequestV1>,
}

impl From<&ContextSummary> for StoredContextSummaryV1 {
    fn from(summary: &ContextSummary) -> Self {
        Self {
            context_epoch: summary.context_epoch().0,
            covered_ledger_entries: summary.covered_ledger_entries(),
            text: summary.text().to_owned(),
            usage: summary.usage().iter().map(Into::into).collect(),
            elapsed_millis: summary.elapsed_millis(),
            diagnostics: summary.diagnostics().iter().map(Into::into).collect(),
            request_models: summary.request_models().map(|(attempt_id, models)| {
                StoredSummaryRequestV1 {
                    attempt_id: attempt_id.clone(),
                    models: models.into(),
                }
            }),
        }
    }
}

impl StoredContextSummaryV1 {
    fn decode(self) -> Result<ContextSummary, RecoveryCodecError> {
        let summary = ContextSummary::new(
            ContextEpoch(self.context_epoch),
            self.covered_ledger_entries,
            self.text,
        )
        .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?
        .with_compaction_metrics(
            self.usage
                .into_iter()
                .map(StoredProviderUsageV4::decode)
                .collect::<Result<Vec<_>, _>>()?,
            self.elapsed_millis,
        )
        .with_diagnostics(
            self.diagnostics
                .into_iter()
                .map(StoredProviderDiagnosticV4::decode)
                .collect::<Result<Vec<_>, _>>()?,
        );
        match self.request_models {
            Some(request) => {
                Ok(summary.with_request_models(request.attempt_id, request.models.decode()?))
            }
            None => Ok(summary),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
enum StoredReducerEvent {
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
        offer: StoredProviderContinuationOfferV1,
    },
    ProviderDispatchNotStartedRecorded {
        attempt_id: ModelAttemptId,
        reason: String,
        truncated: bool,
    },
    ProviderRetryScheduled {
        attempt_id: ModelAttemptId,
        retry_at_unix_ms: u64,
    },
    ProviderTransportEnded {
        attempt_id: ModelAttemptId,
    },
    ModelAttemptTerminalRecorded {
        attempt_id: ModelAttemptId,
        outcome: StoredAttemptOutcomeV1,
    },
    AssistantItemCommitted {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        text: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_private_field"
        )]
        continuation: Option<StoredAssistantContinuationV1>,
    },
    ToolProposalRecorded {
        attempt_id: ModelAttemptId,
        proposal: StoredToolProposalV1,
    },
    ToolIntentRecorded {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent: StoredToolIntentV1,
    },
    HookIntentRecorded {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent: StoredToolIntentV1,
    },
    ToolProposalRejected {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        message: String,
    },
    ToolAuthorizationResolved {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        decision: StoredAuthorizationDecisionV1,
    },
    ToolApprovalRequested {
        #[serde(skip_serializing_if = "Option::is_none")]
        request_rules: Option<Vec<StoredRequestRuleDigest>>,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        approval_id: ApprovalId,
    },
    ToolApprovalResolved {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        approval_id: ApprovalId,
        decision: StoredApprovalDecisionV1,
        #[serde(deserialize_with = "deserialize_required_rejection_note")]
        rejection_note: Option<String>,
    },
    ToolEffectPrepared {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        effect_id: EffectId,
    },
    ToolEffectExecutionStarted {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        effect_id: EffectId,
    },
    ToolEffectOutcomeRecorded {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        effect_id: EffectId,
        outcome: StoredEffectOutcomeV1,
        #[serde(deserialize_with = "deserialize_required_tool_result")]
        result: Option<ToolResult>,
    },
    ToolOutcomeCommitted {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        outcome: StoredCanonicalToolOutcomeV1,
    },
    WorkspaceMutationPrepared {
        record: StoredManagedMutationRecordV3,
    },
    WorkspaceMutationApplied {
        mutation_id: WorkspaceMutationId,
    },
    WorkspaceMutationFinalized {
        mutation_id: WorkspaceMutationId,
    },
    WorkspaceMutationConflictRecorded {
        mutation_id: WorkspaceMutationId,
        reason: StoredManagedMutationConflictReasonV3,
    },
    WorkspaceMutationRecoveryRequired {
        mutation_id: WorkspaceMutationId,
        reason: StoredManagedMutationRecoveryReasonV3,
    },
    ProviderTerminalDetailRecorded {
        attempt_id: ModelAttemptId,
        terminal: StoredProviderTerminalV4,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_present_string"
        )]
        service_tier: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_present_string"
        )]
        speed: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_present_models"
        )]
        models: Option<StoredRequestModelsV1>,
    },
    ProviderUsageRecorded {
        attempt_id: ModelAttemptId,
        usage: StoredProviderUsageV4,
    },
    ProviderDiagnosticRecorded {
        attempt_id: ModelAttemptId,
        diagnostic: StoredProviderDiagnosticV4,
    },
    ProviderResponseRejectionRecorded {
        attempt_id: ModelAttemptId,
        rejection: StoredResponseRejectionV1,
    },
    ProviderOutputObserved {
        attempt_id: ModelAttemptId,
        observation: StoredProviderOutputObservation,
    },
    TurnCommitStarted,
    TurnCommitted,
    TurnInterruptRequested,
    TurnInterrupted,
    TurnFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<TurnFailureReason>,
    },
    RecoveryRequired,
    ContextCompacted(StoredContextSummaryV1),
    FailedContextCompactionRecorded {
        attempt_id: ModelAttemptId,
        rejection: StoredContextCompactionRejectionV1,
        usage: Vec<StoredProviderUsageV4>,
        elapsed_millis: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_present_models"
        )]
        models: Option<StoredRequestModelsV1>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredObservedAssistantItem {
    assistant_item_id: AssistantItemId,
    text: String,
    observed_bytes: usize,
}

impl fmt::Debug for StoredObservedAssistantItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredObservedAssistantItem")
            .field("assistant_item_id", &self.assistant_item_id)
            .field("text", &"<redacted>")
            .field("observed_bytes", &self.observed_bytes)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderOutputObservation {
    items: Vec<StoredObservedAssistantItem>,
    omitted_items: usize,
    omitted_bytes: usize,
}

impl From<&ProviderOutputObservation> for StoredProviderOutputObservation {
    fn from(value: &ProviderOutputObservation) -> Self {
        Self {
            items: value
                .items()
                .iter()
                .map(|item| StoredObservedAssistantItem {
                    assistant_item_id: item.assistant_item_id().clone(),
                    text: item.text().to_owned(),
                    observed_bytes: item.observed_bytes(),
                })
                .collect(),
            omitted_items: value.omitted_items(),
            omitted_bytes: value.omitted_bytes(),
        }
    }
}

impl StoredProviderOutputObservation {
    fn decode(self) -> Result<ProviderOutputObservation, RecoveryCodecError> {
        let items = self
            .items
            .into_iter()
            .map(|item| {
                ObservedAssistantItem::new(item.assistant_item_id, item.text, item.observed_bytes)
                    .map_err(RecoveryCodecError::invalid)
            })
            .collect::<Result<Vec<_>, _>>()?;
        ProviderOutputObservation::new(items, self.omitted_items, self.omitted_bytes)
            .map_err(RecoveryCodecError::invalid)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredObservedAssistantItemMetadata {
    assistant_item_id: AssistantItemId,
    observed_bytes: usize,
    retained_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderOutputObservationMetadata {
    items: Vec<StoredObservedAssistantItemMetadata>,
    omitted_items: usize,
    omitted_bytes: usize,
}

impl From<&ProviderOutputObservationMetadata> for StoredProviderOutputObservationMetadata {
    fn from(value: &ProviderOutputObservationMetadata) -> Self {
        Self {
            items: value
                .items()
                .iter()
                .map(|item| StoredObservedAssistantItemMetadata {
                    assistant_item_id: item.assistant_item_id().clone(),
                    observed_bytes: item.observed_bytes(),
                    retained_bytes: item.retained_bytes(),
                })
                .collect(),
            omitted_items: value.omitted_items(),
            omitted_bytes: value.omitted_bytes(),
        }
    }
}

impl StoredProviderOutputObservationMetadata {
    fn decode(self) -> Result<ProviderOutputObservationMetadata, RecoveryCodecError> {
        let items = self
            .items
            .into_iter()
            .map(|item| {
                ObservedAssistantItemMetadata::new(
                    item.assistant_item_id,
                    item.observed_bytes,
                    item.retained_bytes,
                )
                .map_err(RecoveryCodecError::invalid)
            })
            .collect::<Result<Vec<_>, _>>()?;
        ProviderOutputObservationMetadata::new(items, self.omitted_items, self.omitted_bytes)
            .map_err(RecoveryCodecError::invalid)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum StoredResponseRejectionV1 {
    #[serde(rename = "ReplayCapacityExceeded")]
    Replay {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[serde(rename = "AssistantTextCapacityExceeded")]
    AssistantText {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[serde(rename = "ToolArgumentsCapacityExceeded")]
    ToolArguments {
        actual_bytes: usize,
        limit_bytes: usize,
    },
}

impl From<ResponseRejection> for StoredResponseRejectionV1 {
    fn from(rejection: ResponseRejection) -> Self {
        match rejection {
            ResponseRejection::ReplayCapacityExceeded {
                actual_bytes,
                limit_bytes,
            } => Self::Replay {
                actual_bytes,
                limit_bytes,
            },
            ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes,
                limit_bytes,
            } => Self::AssistantText {
                actual_bytes,
                limit_bytes,
            },
            ResponseRejection::ToolArgumentsCapacityExceeded {
                actual_bytes,
                limit_bytes,
            } => Self::ToolArguments {
                actual_bytes,
                limit_bytes,
            },
        }
    }
}

impl From<StoredResponseRejectionV1> for ResponseRejection {
    fn from(rejection: StoredResponseRejectionV1) -> Self {
        match rejection {
            StoredResponseRejectionV1::Replay {
                actual_bytes,
                limit_bytes,
            } => Self::ReplayCapacityExceeded {
                actual_bytes,
                limit_bytes,
            },
            StoredResponseRejectionV1::AssistantText {
                actual_bytes,
                limit_bytes,
            } => Self::AssistantTextCapacityExceeded {
                actual_bytes,
                limit_bytes,
            },
            StoredResponseRejectionV1::ToolArguments {
                actual_bytes,
                limit_bytes,
            } => Self::ToolArgumentsCapacityExceeded {
                actual_bytes,
                limit_bytes,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredContextCompactionRejectionV1 {
    AbnormalTerminal,
    ToolCallsProposed,
    EmptySummary,
    SummaryTooLarge,
    CandidateContextBudgetExceeded,
    ResponseRejected(StoredResponseRejectionV1),
}

impl From<ContextCompactionRejection> for StoredContextCompactionRejectionV1 {
    fn from(rejection: ContextCompactionRejection) -> Self {
        match rejection {
            ContextCompactionRejection::AbnormalTerminal => Self::AbnormalTerminal,
            ContextCompactionRejection::ToolCallsProposed => Self::ToolCallsProposed,
            ContextCompactionRejection::EmptySummary => Self::EmptySummary,
            ContextCompactionRejection::SummaryTooLarge => Self::SummaryTooLarge,
            ContextCompactionRejection::CandidateContextBudgetExceeded => {
                Self::CandidateContextBudgetExceeded
            }
            ContextCompactionRejection::ResponseRejected(rejection) => {
                Self::ResponseRejected(rejection.into())
            }
        }
    }
}

impl From<StoredContextCompactionRejectionV1> for ContextCompactionRejection {
    fn from(rejection: StoredContextCompactionRejectionV1) -> Self {
        match rejection {
            StoredContextCompactionRejectionV1::AbnormalTerminal => Self::AbnormalTerminal,
            StoredContextCompactionRejectionV1::ToolCallsProposed => Self::ToolCallsProposed,
            StoredContextCompactionRejectionV1::EmptySummary => Self::EmptySummary,
            StoredContextCompactionRejectionV1::SummaryTooLarge => Self::SummaryTooLarge,
            StoredContextCompactionRejectionV1::CandidateContextBudgetExceeded => {
                Self::CandidateContextBudgetExceeded
            }
            StoredContextCompactionRejectionV1::ResponseRejected(rejection) => {
                Self::ResponseRejected(rejection.into())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredUsageSourceV4 {
    ProviderReported,
    LocalEstimate,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredUsageFinalityV4 {
    Provisional,
    Final,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderUsageV4 {
    source: StoredUsageSourceV4,
    finality: StoredUsageFinalityV4,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_creation_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredProviderFailureClassV4 {
    Transport,
    Authentication,
    RateLimit,
    QuotaOrBilling,
    Overload,
    InvalidRequest,
    ContentOrSafetyFilter,
    UnsupportedCapability,
    ProviderError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderRetryAdvice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_before_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
enum StoredProviderTerminalV4 {
    Completed,
    Incomplete {
        reason: String,
    },
    Refused {
        reason: String,
    },
    Failed {
        class: StoredProviderFailureClassV4,
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_advice: Option<StoredProviderRetryAdvice>,
    },
    NotDispatched,
    ProviderConfirmedCancellation,
    AbnormalEof,
    LocalTransportAbort,
    UnconfirmedCancellation,
    UnknownLifecycle {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredProviderDiagnosticDispositionV4 {
    Informational,
    IgnoredOptional,
    RejectedUnsafe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderDiagnosticV4 {
    event_type: String,
    disposition: StoredProviderDiagnosticDispositionV4,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredManagedMutationConflictReasonV3 {
    ExpectedBaseChanged,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredManagedMutationRecoveryReasonV3 {
    AtomicPublicationOutcomeUnknown,
    DirectoryDurabilityUnknown,
    NamespaceChanged,
    FilesystemOutcomeUnknown,
}

impl From<ManagedMutationConflictReason> for StoredManagedMutationConflictReasonV3 {
    fn from(value: ManagedMutationConflictReason) -> Self {
        match value {
            ManagedMutationConflictReason::ExpectedBaseChanged => Self::ExpectedBaseChanged,
        }
    }
}

impl From<StoredManagedMutationConflictReasonV3> for ManagedMutationConflictReason {
    fn from(value: StoredManagedMutationConflictReasonV3) -> Self {
        match value {
            StoredManagedMutationConflictReasonV3::ExpectedBaseChanged => Self::ExpectedBaseChanged,
        }
    }
}

impl From<ManagedMutationRecoveryReason> for StoredManagedMutationRecoveryReasonV3 {
    fn from(value: ManagedMutationRecoveryReason) -> Self {
        match value {
            ManagedMutationRecoveryReason::AtomicPublicationOutcomeUnknown => {
                Self::AtomicPublicationOutcomeUnknown
            }
            ManagedMutationRecoveryReason::DirectoryDurabilityUnknown => {
                Self::DirectoryDurabilityUnknown
            }
            ManagedMutationRecoveryReason::NamespaceChanged => Self::NamespaceChanged,
            ManagedMutationRecoveryReason::FilesystemOutcomeUnknown => {
                Self::FilesystemOutcomeUnknown
            }
        }
    }
}

impl From<StoredManagedMutationRecoveryReasonV3> for ManagedMutationRecoveryReason {
    fn from(value: StoredManagedMutationRecoveryReasonV3) -> Self {
        match value {
            StoredManagedMutationRecoveryReasonV3::AtomicPublicationOutcomeUnknown => {
                Self::AtomicPublicationOutcomeUnknown
            }
            StoredManagedMutationRecoveryReasonV3::DirectoryDurabilityUnknown => {
                Self::DirectoryDurabilityUnknown
            }
            StoredManagedMutationRecoveryReasonV3::NamespaceChanged => Self::NamespaceChanged,
            StoredManagedMutationRecoveryReasonV3::FilesystemOutcomeUnknown => {
                Self::FilesystemOutcomeUnknown
            }
        }
    }
}

impl From<UsageSource> for StoredUsageSourceV4 {
    fn from(value: UsageSource) -> Self {
        match value {
            UsageSource::ProviderReported => Self::ProviderReported,
            UsageSource::LocalEstimate => Self::LocalEstimate,
        }
    }
}

impl From<StoredUsageSourceV4> for UsageSource {
    fn from(value: StoredUsageSourceV4) -> Self {
        match value {
            StoredUsageSourceV4::ProviderReported => Self::ProviderReported,
            StoredUsageSourceV4::LocalEstimate => Self::LocalEstimate,
        }
    }
}

impl From<UsageFinality> for StoredUsageFinalityV4 {
    fn from(value: UsageFinality) -> Self {
        match value {
            UsageFinality::Provisional => Self::Provisional,
            UsageFinality::Final => Self::Final,
        }
    }
}

impl From<StoredUsageFinalityV4> for UsageFinality {
    fn from(value: StoredUsageFinalityV4) -> Self {
        match value {
            StoredUsageFinalityV4::Provisional => Self::Provisional,
            StoredUsageFinalityV4::Final => Self::Final,
        }
    }
}

impl From<&ProviderUsage> for StoredProviderUsageV4 {
    fn from(value: &ProviderUsage) -> Self {
        Self {
            source: value.source().into(),
            finality: value.finality().into(),
            input_tokens: value.input_tokens(),
            output_tokens: value.output_tokens(),
            cached_input_tokens: value.cached_input_tokens(),
            cache_creation_input_tokens: value.cache_creation_input_tokens(),
            reasoning_tokens: value.reasoning_tokens(),
            total_tokens: value.total_tokens(),
        }
    }
}

impl StoredProviderUsageV4 {
    fn decode(self) -> Result<ProviderUsage, RecoveryCodecError> {
        ProviderUsage::new(
            self.source.into(),
            self.finality.into(),
            self.input_tokens,
            self.output_tokens,
            self.cached_input_tokens,
            self.reasoning_tokens,
            self.total_tokens,
        )
        .and_then(|usage| usage.with_cache_creation_input_tokens(self.cache_creation_input_tokens))
        .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

impl From<ProviderFailureClass> for StoredProviderFailureClassV4 {
    fn from(value: ProviderFailureClass) -> Self {
        match value {
            ProviderFailureClass::Transport => Self::Transport,
            ProviderFailureClass::Authentication => Self::Authentication,
            ProviderFailureClass::RateLimit => Self::RateLimit,
            ProviderFailureClass::QuotaOrBilling => Self::QuotaOrBilling,
            ProviderFailureClass::Overload => Self::Overload,
            ProviderFailureClass::InvalidRequest => Self::InvalidRequest,
            ProviderFailureClass::ContentOrSafetyFilter => Self::ContentOrSafetyFilter,
            ProviderFailureClass::UnsupportedCapability => Self::UnsupportedCapability,
            ProviderFailureClass::ProviderError => Self::ProviderError,
        }
    }
}

impl From<StoredProviderFailureClassV4> for ProviderFailureClass {
    fn from(value: StoredProviderFailureClassV4) -> Self {
        match value {
            StoredProviderFailureClassV4::Transport => Self::Transport,
            StoredProviderFailureClassV4::Authentication => Self::Authentication,
            StoredProviderFailureClassV4::RateLimit => Self::RateLimit,
            StoredProviderFailureClassV4::QuotaOrBilling => Self::QuotaOrBilling,
            StoredProviderFailureClassV4::Overload => Self::Overload,
            StoredProviderFailureClassV4::InvalidRequest => Self::InvalidRequest,
            StoredProviderFailureClassV4::ContentOrSafetyFilter => Self::ContentOrSafetyFilter,
            StoredProviderFailureClassV4::UnsupportedCapability => Self::UnsupportedCapability,
            StoredProviderFailureClassV4::ProviderError => Self::ProviderError,
        }
    }
}

impl From<&ProviderTerminal> for StoredProviderTerminalV4 {
    fn from(value: &ProviderTerminal) -> Self {
        match value.cause() {
            None => Self::Completed,
            Some(ProviderTerminalCause::Incomplete(reason)) => Self::Incomplete {
                reason: reason.as_str().to_owned(),
            },
            Some(ProviderTerminalCause::Refusal(reason)) => Self::Refused {
                reason: reason.as_str().to_owned(),
            },
            Some(ProviderTerminalCause::Failure(error)) => Self::Failed {
                class: error.class().into(),
                code: error.code().to_owned(),
                message: error.message().to_owned(),
                retry_advice: error
                    .retry_advice()
                    .map(|advice| StoredProviderRetryAdvice {
                        not_before_unix_ms: advice.not_before_unix_ms(),
                    }),
            },
            Some(ProviderTerminalCause::NotDispatched) => Self::NotDispatched,
            Some(ProviderTerminalCause::ProviderConfirmedCancellation) => {
                Self::ProviderConfirmedCancellation
            }
            Some(ProviderTerminalCause::AbnormalEof) => Self::AbnormalEof,
            Some(ProviderTerminalCause::LocalTransportAbort) => Self::LocalTransportAbort,
            Some(ProviderTerminalCause::UnconfirmedCancellation) => Self::UnconfirmedCancellation,
            Some(ProviderTerminalCause::UnknownLifecycle(reason)) => Self::UnknownLifecycle {
                reason: reason.as_str().to_owned(),
            },
        }
    }
}

impl StoredProviderTerminalV4 {
    fn decode(self) -> Result<ProviderTerminal, RecoveryCodecError> {
        match self {
            Self::Completed => Ok(ProviderTerminal::completed()),
            Self::Incomplete { reason } => ProviderTerminal::incomplete(reason),
            Self::Refused { reason } => ProviderTerminal::refused(reason),
            Self::Failed {
                class,
                code,
                message,
                retry_advice,
            } => SafeProviderError::new(class.into(), code, message).map(|error| {
                let error = match retry_advice {
                    Some(advice) => {
                        error.with_retry_advice(ProviderRetryAdvice::new(advice.not_before_unix_ms))
                    }
                    None => error,
                };
                ProviderTerminal::failed(error)
            }),
            Self::NotDispatched => Ok(ProviderTerminal::not_dispatched()),
            Self::ProviderConfirmedCancellation => {
                Ok(ProviderTerminal::provider_confirmed_cancelled())
            }
            Self::AbnormalEof => Ok(ProviderTerminal::abnormal_eof()),
            Self::LocalTransportAbort => Ok(ProviderTerminal::local_transport_abort()),
            Self::UnconfirmedCancellation => Ok(ProviderTerminal::unconfirmed_cancellation()),
            Self::UnknownLifecycle { reason } => ProviderTerminal::unknown_lifecycle(reason),
        }
        .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

impl From<ProviderDiagnosticDisposition> for StoredProviderDiagnosticDispositionV4 {
    fn from(value: ProviderDiagnosticDisposition) -> Self {
        match value {
            ProviderDiagnosticDisposition::Informational => Self::Informational,
            ProviderDiagnosticDisposition::IgnoredOptional => Self::IgnoredOptional,
            ProviderDiagnosticDisposition::RejectedUnsafe => Self::RejectedUnsafe,
        }
    }
}

impl From<StoredProviderDiagnosticDispositionV4> for ProviderDiagnosticDisposition {
    fn from(value: StoredProviderDiagnosticDispositionV4) -> Self {
        match value {
            StoredProviderDiagnosticDispositionV4::Informational => Self::Informational,
            StoredProviderDiagnosticDispositionV4::IgnoredOptional => Self::IgnoredOptional,
            StoredProviderDiagnosticDispositionV4::RejectedUnsafe => Self::RejectedUnsafe,
        }
    }
}

impl From<&ProviderDiagnostic> for StoredProviderDiagnosticV4 {
    fn from(value: &ProviderDiagnostic) -> Self {
        Self {
            event_type: value.event_type().to_owned(),
            disposition: value.disposition().into(),
        }
    }
}

impl StoredProviderDiagnosticV4 {
    fn decode(self) -> Result<ProviderDiagnostic, RecoveryCodecError> {
        ProviderDiagnostic::new(self.event_type, self.disposition.into())
            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
    }
}

impl From<&ReducerEvent> for StoredReducerEvent {
    fn from(event: &ReducerEvent) -> Self {
        match event {
            ReducerEvent::TurnStarted { turn_id } => Self::TurnStarted {
                turn_id: turn_id.clone(),
            },
            ReducerEvent::TurnInputAccepted { turn_id } => Self::TurnInputAccepted {
                turn_id: turn_id.clone(),
            },
            ReducerEvent::ReviewStarted { review } => Self::ReviewStarted {
                review: review.clone(),
            },
            ReducerEvent::ReviewOutcomeCommitted { review } => Self::ReviewOutcomeCommitted {
                review: review.clone(),
            },
            ReducerEvent::LocalShellStarted { shell } => Self::LocalShellStarted {
                shell: shell.clone(),
            },
            ReducerEvent::LocalShellOutcomeCommitted { shell } => {
                Self::LocalShellOutcomeCommitted {
                    shell: shell.clone(),
                }
            }
            ReducerEvent::ModelAttemptStarted { attempt_id } => Self::ModelAttemptStarted {
                attempt_id: attempt_id.clone(),
            },
            ReducerEvent::ProviderContinuationSelected {
                attempt_id,
                checkpoint_attempt_id,
            } => Self::ProviderContinuationSelected {
                attempt_id: attempt_id.clone(),
                checkpoint_attempt_id: checkpoint_attempt_id.clone(),
            },
            ReducerEvent::ProviderContinuationOffered { attempt_id, offer } => {
                Self::ProviderContinuationOffered {
                    attempt_id: attempt_id.clone(),
                    offer: offer.into(),
                }
            }
            ReducerEvent::ProviderDispatchNotStartedRecorded {
                attempt_id,
                dispatch_not_started,
            } => Self::ProviderDispatchNotStartedRecorded {
                attempt_id: attempt_id.clone(),
                reason: dispatch_not_started.reason().to_owned(),
                truncated: dispatch_not_started.truncated(),
            },
            ReducerEvent::ProviderRetryScheduled {
                attempt_id,
                retry_at_unix_ms,
            } => Self::ProviderRetryScheduled {
                attempt_id: attempt_id.clone(),
                retry_at_unix_ms: *retry_at_unix_ms,
            },
            ReducerEvent::ProviderTransportEnded { attempt_id } => Self::ProviderTransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ReducerEvent::ModelAttemptTerminalRecorded {
                attempt_id,
                outcome,
            } => Self::ModelAttemptTerminalRecorded {
                attempt_id: attempt_id.clone(),
                outcome: (*outcome).into(),
            },
            ReducerEvent::AssistantItemCommitted { attempt_id, item } => {
                Self::AssistantItemCommitted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.assistant_item_id().clone(),
                    text: item.text().to_owned(),
                    continuation: item.continuation().map(Into::into),
                }
            }
            ReducerEvent::ToolProposalRecorded {
                attempt_id,
                proposal,
            } => Self::ToolProposalRecorded {
                attempt_id: attempt_id.clone(),
                proposal: proposal.into(),
            },
            ReducerEvent::ToolIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
            } => Self::ToolIntentRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent: intent.into(),
            },
            ReducerEvent::HookIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
            } => Self::HookIntentRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent: intent.into(),
            },
            ReducerEvent::ToolProposalRejected {
                attempt_id,
                tool_call_id,
                message,
            } => Self::ToolProposalRejected {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                message: message.clone(),
            },
            ReducerEvent::ToolAuthorizationResolved {
                attempt_id,
                tool_call_id,
                intent_digest,
                decision,
            } => Self::ToolAuthorizationResolved {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                decision: (*decision).into(),
            },
            ReducerEvent::ToolApprovalRequested {
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                request_rules,
            } => Self::ToolApprovalRequested {
                request_rules: request_rules
                    .as_ref()
                    .map(|rules| rules.iter().map(StoredRequestRuleDigest::from).collect()),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                approval_id: approval_id.clone(),
            },
            ReducerEvent::ToolApprovalResolved {
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                decision,
                rejection_note,
            } => Self::ToolApprovalResolved {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                approval_id: approval_id.clone(),
                decision: (*decision).into(),
                rejection_note: rejection_note.clone(),
            },
            ReducerEvent::ToolEffectPrepared {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
            } => Self::ToolEffectPrepared {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                effect_id: effect_id.clone(),
            },
            ReducerEvent::ToolEffectExecutionStarted {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
            } => Self::ToolEffectExecutionStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                effect_id: effect_id.clone(),
            },
            ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
                outcome,
                result,
            } => Self::ToolEffectOutcomeRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                effect_id: effect_id.clone(),
                outcome: (*outcome).into(),
                result: result.clone(),
            },
            ReducerEvent::ToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome,
            } => Self::ToolOutcomeCommitted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                outcome: outcome.into(),
            },
            ReducerEvent::WorkspaceMutationPrepared { record } => Self::WorkspaceMutationPrepared {
                record: record.as_ref().into(),
            },
            ReducerEvent::WorkspaceMutationApplied { mutation_id } => {
                Self::WorkspaceMutationApplied {
                    mutation_id: mutation_id.clone(),
                }
            }
            ReducerEvent::WorkspaceMutationFinalized { mutation_id } => {
                Self::WorkspaceMutationFinalized {
                    mutation_id: mutation_id.clone(),
                }
            }
            ReducerEvent::WorkspaceMutationConflictRecorded {
                mutation_id,
                reason,
            } => Self::WorkspaceMutationConflictRecorded {
                mutation_id: mutation_id.clone(),
                reason: (*reason).into(),
            },
            ReducerEvent::WorkspaceMutationRecoveryRequired {
                mutation_id,
                reason,
            } => Self::WorkspaceMutationRecoveryRequired {
                mutation_id: mutation_id.clone(),
                reason: (*reason).into(),
            },
            ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id,
                terminal,
            } => Self::ProviderTerminalDetailRecorded {
                attempt_id: attempt_id.clone(),
                terminal: terminal.into(),
                service_tier: terminal.service_tier().map(|tier| tier.as_str().to_owned()),
                speed: terminal.speed().map(|speed| speed.as_str().to_owned()),
                models: terminal.models().map(Into::into),
            },
            ReducerEvent::ProviderUsageRecorded { attempt_id, usage } => {
                Self::ProviderUsageRecorded {
                    attempt_id: attempt_id.clone(),
                    usage: usage.into(),
                }
            }
            ReducerEvent::ProviderDiagnosticRecorded {
                attempt_id,
                diagnostic,
            } => Self::ProviderDiagnosticRecorded {
                attempt_id: attempt_id.clone(),
                diagnostic: diagnostic.into(),
            },
            ReducerEvent::ProviderResponseRejectionRecorded {
                attempt_id,
                rejection,
            } => Self::ProviderResponseRejectionRecorded {
                attempt_id: attempt_id.clone(),
                rejection: (*rejection).into(),
            },
            ReducerEvent::ProviderOutputObserved {
                attempt_id,
                observation,
            } => Self::ProviderOutputObserved {
                attempt_id: attempt_id.clone(),
                observation: observation.into(),
            },
            ReducerEvent::TurnCommitStarted => Self::TurnCommitStarted,
            ReducerEvent::TurnCommitted => Self::TurnCommitted,
            ReducerEvent::TurnInterruptRequested => Self::TurnInterruptRequested,
            ReducerEvent::TurnInterrupted => Self::TurnInterrupted,
            ReducerEvent::TurnFailed { reason } => Self::TurnFailed { reason: *reason },
            ReducerEvent::RecoveryRequired => Self::RecoveryRequired,
            ReducerEvent::ContextCompacted { summary } => Self::ContextCompacted(summary.into()),
            ReducerEvent::FailedContextCompactionRecorded {
                attempt_id,
                models,
                rejection,
                usage,
                elapsed_millis,
            } => Self::FailedContextCompactionRecorded {
                attempt_id: attempt_id.clone(),
                models: models.as_ref().map(Into::into),
                rejection: (*rejection).into(),
                usage: usage.iter().map(Into::into).collect(),
                elapsed_millis: *elapsed_millis,
            },
        }
    }
}

impl StoredReducerEvent {
    fn decode(self) -> Result<ReducerEvent, RecoveryCodecError> {
        let digest = |value: String| {
            IntentDigest::new(value).map_err(|error| RecoveryCodecError::invalid(error.to_string()))
        };
        Ok(match self {
            Self::TurnStarted { turn_id } => ReducerEvent::TurnStarted { turn_id },
            Self::TurnInputAccepted { turn_id } => ReducerEvent::TurnInputAccepted { turn_id },
            Self::ReviewStarted { review } => ReducerEvent::ReviewStarted { review },
            Self::ReviewOutcomeCommitted { review } => {
                ReducerEvent::ReviewOutcomeCommitted { review }
            }
            Self::LocalShellStarted { shell } => ReducerEvent::LocalShellStarted { shell },
            Self::LocalShellOutcomeCommitted { shell } => {
                ReducerEvent::LocalShellOutcomeCommitted { shell }
            }
            Self::ModelAttemptStarted { attempt_id } => {
                ReducerEvent::ModelAttemptStarted { attempt_id }
            }
            Self::ProviderContinuationSelected {
                attempt_id,
                checkpoint_attempt_id,
            } => ReducerEvent::ProviderContinuationSelected {
                attempt_id,
                checkpoint_attempt_id,
            },
            Self::ProviderContinuationOffered { attempt_id, offer } => {
                ReducerEvent::ProviderContinuationOffered {
                    attempt_id,
                    offer: offer.decode()?,
                }
            }
            Self::ProviderDispatchNotStartedRecorded {
                attempt_id,
                reason,
                truncated,
            } => ReducerEvent::ProviderDispatchNotStartedRecorded {
                attempt_id,
                dispatch_not_started: ProviderDispatchNotStarted::new(reason, truncated)
                    .map_err(RecoveryCodecError::invalid)?,
            },
            Self::ProviderRetryScheduled {
                attempt_id,
                retry_at_unix_ms,
            } => ReducerEvent::ProviderRetryScheduled {
                attempt_id,
                retry_at_unix_ms,
            },
            Self::ProviderTransportEnded { attempt_id } => {
                ReducerEvent::ProviderTransportEnded { attempt_id }
            }
            Self::ModelAttemptTerminalRecorded {
                attempt_id,
                outcome,
            } => ReducerEvent::ModelAttemptTerminalRecorded {
                attempt_id,
                outcome: outcome.into(),
            },
            Self::AssistantItemCommitted {
                attempt_id,
                assistant_item_id,
                text,
                continuation,
            } => ReducerEvent::AssistantItemCommitted {
                attempt_id,
                item: CommittedAssistantItem::new(assistant_item_id, text)
                    .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?
                    .with_continuation(
                        continuation
                            .map(StoredAssistantContinuationV1::decode)
                            .transpose()?,
                    ),
            },
            Self::ToolProposalRecorded {
                attempt_id,
                proposal,
            } => ReducerEvent::ToolProposalRecorded {
                attempt_id,
                proposal: proposal.decode()?,
            },
            Self::ToolIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
            } => ReducerEvent::ToolIntentRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent: intent.decode()?,
            },
            Self::HookIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
            } => ReducerEvent::HookIntentRecorded {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent: intent.decode()?,
            },
            Self::ToolProposalRejected {
                attempt_id,
                tool_call_id,
                message,
            } => ReducerEvent::ToolProposalRejected {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                message,
            },
            Self::ToolAuthorizationResolved {
                attempt_id,
                tool_call_id,
                intent_digest,
                decision,
            } => ReducerEvent::ToolAuthorizationResolved {
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                decision: decision.into(),
            },
            Self::ToolApprovalRequested {
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                request_rules,
            } => ReducerEvent::ToolApprovalRequested {
                request_rules: request_rules
                    .map(|rules| {
                        rules
                            .into_iter()
                            .map(StoredRequestRuleDigest::restore)
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()?
                    .map(Into::into),
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                approval_id,
            },
            Self::ToolApprovalResolved {
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                decision,
                rejection_note,
            } => ReducerEvent::ToolApprovalResolved {
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                approval_id,
                decision: decision.into(),
                rejection_note,
            },
            Self::ToolEffectPrepared {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
            } => ReducerEvent::ToolEffectPrepared {
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                effect_id,
            },
            Self::ToolEffectExecutionStarted {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
            } => ReducerEvent::ToolEffectExecutionStarted {
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                effect_id,
            },
            Self::ToolEffectOutcomeRecorded {
                attempt_id,
                tool_call_id,
                intent_digest,
                effect_id,
                outcome,
                result,
            } => ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                effect_id,
                outcome: outcome.into(),
                result,
            },
            Self::ToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome,
            } => ReducerEvent::ToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                outcome: outcome.decode()?,
            },
            Self::WorkspaceMutationPrepared { record } => ReducerEvent::WorkspaceMutationPrepared {
                record: Box::new(record.decode()?),
            },
            Self::WorkspaceMutationApplied { mutation_id } => {
                ReducerEvent::WorkspaceMutationApplied { mutation_id }
            }
            Self::WorkspaceMutationFinalized { mutation_id } => {
                ReducerEvent::WorkspaceMutationFinalized { mutation_id }
            }
            Self::WorkspaceMutationConflictRecorded {
                mutation_id,
                reason,
            } => ReducerEvent::WorkspaceMutationConflictRecorded {
                mutation_id,
                reason: reason.into(),
            },
            Self::WorkspaceMutationRecoveryRequired {
                mutation_id,
                reason,
            } => ReducerEvent::WorkspaceMutationRecoveryRequired {
                mutation_id,
                reason: reason.into(),
            },
            Self::ProviderTerminalDetailRecorded {
                attempt_id,
                terminal,
                service_tier,
                speed,
                models,
            } => {
                let terminal = terminal.decode()?;
                let terminal = match service_tier {
                    Some(value) => terminal.with_service_tier(
                        ProviderServiceTier::new(value)
                            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
                    ),
                    None => terminal,
                };
                let terminal = match speed {
                    Some(value) => terminal.with_speed(
                        ProviderSpeed::new(value)
                            .map_err(|error| RecoveryCodecError::invalid(error.to_string()))?,
                    ),
                    None => terminal,
                };
                let terminal = match models {
                    Some(models) => terminal.with_models(models.decode()?),
                    None => terminal,
                };
                ReducerEvent::ProviderTerminalDetailRecorded {
                    attempt_id,
                    terminal,
                }
            }
            Self::ProviderUsageRecorded { attempt_id, usage } => {
                ReducerEvent::ProviderUsageRecorded {
                    attempt_id,
                    usage: usage.decode()?,
                }
            }
            Self::ProviderDiagnosticRecorded {
                attempt_id,
                diagnostic,
            } => ReducerEvent::ProviderDiagnosticRecorded {
                attempt_id,
                diagnostic: diagnostic.decode()?,
            },
            Self::ProviderResponseRejectionRecorded {
                attempt_id,
                rejection,
            } => ReducerEvent::ProviderResponseRejectionRecorded {
                attempt_id,
                rejection: rejection.into(),
            },
            Self::ProviderOutputObserved {
                attempt_id,
                observation,
            } => ReducerEvent::ProviderOutputObserved {
                attempt_id,
                observation: observation.decode()?,
            },
            Self::TurnCommitStarted => ReducerEvent::TurnCommitStarted,
            Self::TurnCommitted => ReducerEvent::TurnCommitted,
            Self::TurnInterruptRequested => ReducerEvent::TurnInterruptRequested,
            Self::TurnInterrupted => ReducerEvent::TurnInterrupted,
            Self::TurnFailed { reason } => ReducerEvent::TurnFailed { reason },
            Self::RecoveryRequired => ReducerEvent::RecoveryRequired,
            Self::ContextCompacted(summary) => ReducerEvent::ContextCompacted {
                summary: summary.decode()?,
            },
            Self::FailedContextCompactionRecorded {
                attempt_id,
                models,
                rejection,
                usage,
                elapsed_millis,
            } => ReducerEvent::FailedContextCompactionRecorded {
                attempt_id,
                models: models.map(StoredRequestModelsV1::decode).transpose()?,
                rejection: rejection.into(),
                usage: usage
                    .into_iter()
                    .map(StoredProviderUsageV4::decode)
                    .collect::<Result<Vec<_>, _>>()?,
                elapsed_millis,
            },
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", deny_unknown_fields)]
enum StoredLedgerEntryV1 {
    UserInputAccepted {
        turn_id: TurnId,
        #[serde(default, skip_serializing_if = "is_user_input_source")]
        source: StoredTurnInputSource,
        input: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<StoredInputAttachmentV1>,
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
    FinalAssistantItemCommitted {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        text: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_private_field"
        )]
        continuation: Option<StoredAssistantContinuationV1>,
    },
    ProviderResponseRejectionRecorded {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        rejection: StoredResponseRejectionV1,
    },
    ProviderOutputObserved {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        observation: StoredProviderOutputObservationMetadata,
    },
    CanonicalToolIntentRecorded {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent: StoredToolIntentV1,
    },
    ToolProposalRejected {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        message: String,
    },
    ApprovalResolved {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        approval_id: ApprovalId,
        decision: StoredApprovalDecisionV1,
        #[serde(deserialize_with = "deserialize_required_rejection_note")]
        rejection_note: Option<String>,
    },
    CanonicalToolOutcomeCommitted {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: String,
        outcome: StoredCanonicalToolOutcomeV1,
    },
    ContextSummaryCommitted(StoredContextSummaryV1),
}

impl From<&SemanticLedgerEntry> for StoredLedgerEntryV1 {
    fn from(entry: &SemanticLedgerEntry) -> Self {
        match entry {
            SemanticLedgerEntry::UserInputAccepted {
                turn_id,
                source,
                input,
                attachments,
            } => Self::UserInputAccepted {
                turn_id: turn_id.clone(),
                source: (*source).into(),
                input: input.clone(),
                attachments: attachments.iter().map(Into::into).collect(),
            },
            SemanticLedgerEntry::ReviewStarted { review } => Self::ReviewStarted {
                review: review.clone(),
            },
            SemanticLedgerEntry::ReviewOutcomeCommitted { review } => {
                Self::ReviewOutcomeCommitted {
                    review: review.clone(),
                }
            }
            SemanticLedgerEntry::LocalShellStarted { shell } => Self::LocalShellStarted {
                shell: shell.clone(),
            },
            SemanticLedgerEntry::LocalShellOutcomeCommitted { shell } => {
                Self::LocalShellOutcomeCommitted {
                    shell: shell.clone(),
                }
            }
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                continuation,
            } => Self::FinalAssistantItemCommitted {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                text: text.clone(),
                continuation: continuation.as_ref().map(Into::into),
            },
            SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id,
                attempt_id,
                rejection,
            } => Self::ProviderResponseRejectionRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                rejection: (*rejection).into(),
            },
            SemanticLedgerEntry::ProviderOutputObserved {
                turn_id,
                attempt_id,
                observation,
            } => Self::ProviderOutputObserved {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                observation: observation.into(),
            },
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                tool_call_id,
                intent,
                ..
            } => Self::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent: intent.into(),
            },
            SemanticLedgerEntry::ToolProposalRejected {
                turn_id,
                attempt_id,
                tool_call_id,
                message,
                ..
            } => Self::ToolProposalRejected {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                message: message.clone(),
            },
            SemanticLedgerEntry::ApprovalResolved {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                decision,
                rejection_note,
            } => Self::ApprovalResolved {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                approval_id: approval_id.clone(),
                decision: (*decision).into(),
                rejection_note: rejection_note.clone(),
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome,
            } => Self::CanonicalToolOutcomeCommitted {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                outcome: outcome.into(),
            },
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => {
                Self::ContextSummaryCommitted(summary.into())
            }
        }
    }
}

impl StoredLedgerEntryV1 {
    fn decode(self, proposals: &ProposalMap) -> Result<SemanticLedgerEntry, RecoveryCodecError> {
        let digest = |value: String| {
            IntentDigest::new(value).map_err(|error| RecoveryCodecError::invalid(error.to_string()))
        };
        Ok(match self {
            Self::UserInputAccepted {
                turn_id,
                source,
                input,
                attachments,
            } => SemanticLedgerEntry::UserInputAccepted {
                turn_id,
                source: source.into(),
                input,
                attachments: attachments
                    .into_iter()
                    .map(StoredInputAttachmentV1::decode)
                    .collect::<Result<Vec<_>, _>>()?,
            },
            Self::ReviewStarted { review } => SemanticLedgerEntry::ReviewStarted { review },
            Self::ReviewOutcomeCommitted { review } => {
                SemanticLedgerEntry::ReviewOutcomeCommitted { review }
            }
            Self::LocalShellStarted { shell } => SemanticLedgerEntry::LocalShellStarted { shell },
            Self::LocalShellOutcomeCommitted { shell } => {
                SemanticLedgerEntry::LocalShellOutcomeCommitted { shell }
            }
            Self::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                continuation,
            } => SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                continuation: continuation
                    .map(StoredAssistantContinuationV1::decode)
                    .transpose()?,
            },
            Self::ProviderResponseRejectionRecorded {
                turn_id,
                attempt_id,
                rejection,
            } => SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id,
                attempt_id,
                rejection: rejection.into(),
            },
            Self::ProviderOutputObserved {
                turn_id,
                attempt_id,
                observation,
            } => SemanticLedgerEntry::ProviderOutputObserved {
                turn_id,
                attempt_id,
                observation: observation.decode()?,
            },
            Self::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                tool_call_id,
                intent,
            } => {
                let proposal = proposal_for(proposals, &attempt_id, &tool_call_id)?;
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    proposal,
                    intent: intent.decode()?,
                }
            }
            Self::ToolProposalRejected {
                turn_id,
                attempt_id,
                tool_call_id,
                message,
            } => {
                let proposal = proposal_for(proposals, &attempt_id, &tool_call_id)?;
                SemanticLedgerEntry::ToolProposalRejected {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    proposal,
                    message,
                }
            }
            Self::ApprovalResolved {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                decision,
                rejection_note,
            } => SemanticLedgerEntry::ApprovalResolved {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                approval_id,
                decision: decision.into(),
                rejection_note,
            },
            Self::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome,
            } => SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest: digest(intent_digest)?,
                outcome: outcome.decode()?,
            },
            Self::ContextSummaryCommitted(summary) => {
                SemanticLedgerEntry::ContextSummaryCommitted {
                    summary: summary.decode()?,
                }
            }
        })
    }
}

fn proposal_for(
    proposals: &ProposalMap,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
) -> Result<ToolProposal, RecoveryCodecError> {
    proposals
        .get(&(attempt_id.clone(), tool_call_id.clone()))
        .cloned()
        .ok_or_else(|| {
            RecoveryCodecError::invalid(format!(
                "semantic ledger Tool proposal {} has no recorded proposal",
                tool_call_id.as_str()
            ))
        })
}

pub(crate) fn hook_intent_proposal(
    intent: &ToolIntent,
) -> Result<ToolProposal, RecoveryCodecError> {
    ToolProposal::new(
        intent.tool_call_id().clone(),
        intent.normalized_operation().to_owned(),
        intent.normalized_arguments().to_owned(),
    )
    .map_err(|error| RecoveryCodecError::invalid(error.to_string()))
}

pub(crate) fn encode_event(event: &ReducerEvent) -> Result<String, RecoveryCodecError> {
    Ok(serde_json::to_string(&StoredReducerEvent::from(event))?)
}

pub(crate) fn decode_event(payload: &str) -> Result<ReducerEvent, RecoveryCodecError> {
    serde_json::from_str::<StoredReducerEvent>(payload)?.decode()
}

pub(crate) fn encode_ledger(entry: &SemanticLedgerEntry) -> Result<String, RecoveryCodecError> {
    Ok(serde_json::to_string(&StoredLedgerEntryV1::from(entry))?)
}

pub(crate) fn decode_ledger(
    payload: &str,
    proposals: &ProposalMap,
) -> Result<SemanticLedgerEntry, RecoveryCodecError> {
    serde_json::from_str::<StoredLedgerEntryV1>(payload)?.decode(proposals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqliteRuntimeJournal;
    use codepursuit_core::{
        JournalCommit, ReducerAction, ReducerCommand, TurnTerminalState, reduce,
    };
    use codepursuit_protocol::{
        CommandId, EffectDisposition, EffectNotExecuted, EffectNotExecutedReason,
        EffectToolOutcome, NotExecutedToolOutcome, ToolNotExecutedReason,
    };

    fn id<T>(
        value: &str,
        constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
    ) -> T {
        constructor(value.to_owned()).unwrap()
    }

    fn fixtures() -> (
        TurnId,
        ModelAttemptId,
        ToolCallId,
        ApprovalId,
        IntentDigest,
        ToolProposal,
        ToolIntent,
    ) {
        let turn_id = id("codec-turn", TurnId::new);
        let attempt_id = id("codec-attempt", ModelAttemptId::new);
        let tool_call_id = id("codec-call", ToolCallId::new);
        let approval_id = id("codec-approval", ApprovalId::new);
        let proposal = ToolProposal::new(
            tool_call_id.clone(),
            "write_file".to_owned(),
            "{\"path\":\"README.md\"}".to_owned(),
        )
        .unwrap();
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                "codec",
                id("codec-workspace", WorkspaceId::new),
            )
            .unwrap(),
            "write_file".to_owned(),
            "{\"path\":\"README.md\"}".to_owned(),
            vec!["workspace:README.md".to_owned()],
            vec!["example.invalid".to_owned()],
            vec![
                PlannedEffect::new(
                    id("codec-effect-safe", EffectId::new),
                    EffectRecovery::SafeRetry,
                ),
                PlannedEffect::new(
                    id("codec-effect-idempotent", EffectId::new),
                    EffectRecovery::RetryWithIdempotencyKey(
                        IdempotencyKey::new("codec-key").unwrap(),
                    ),
                ),
                PlannedEffect::new(
                    id("codec-effect-reconcile", EffectId::new),
                    EffectRecovery::ReconcileBeforeRetry,
                ),
                PlannedEffect::new(
                    id("codec-effect-manual", EffectId::new),
                    EffectRecovery::ManualRecovery,
                ),
            ],
        )
        .unwrap();
        let digest = intent.digest().clone();
        (
            turn_id,
            attempt_id,
            tool_call_id,
            approval_id,
            digest,
            proposal,
            intent,
        )
    }

    fn canonical_outcomes() -> Vec<CanonicalToolOutcome> {
        let effect = |name: &str| id(name, EffectId::new);
        let mut outcomes = vec![
            CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: effect("codec-single-effect"),
                outcome: EffectOutcome::Applied,
                result: None,
            }),
            CanonicalToolOutcome::Effects(
                EffectsToolOutcome::new(vec![
                    EffectDisposition::Observed(EffectToolOutcome {
                        effect_id: effect("codec-observed-effect"),
                        outcome: EffectOutcome::Failed,
                        result: None,
                    }),
                    EffectDisposition::NotExecuted(EffectNotExecuted {
                        effect_id: effect("codec-skipped-effect"),
                        reason: EffectNotExecutedReason::PriorEffectDidNotApply,
                    }),
                ])
                .unwrap(),
            ),
            CanonicalToolOutcome::Effects(
                EffectsToolOutcome::new(vec![
                    EffectDisposition::Observed(EffectToolOutcome {
                        effect_id: effect("codec-interrupt-applied-effect"),
                        outcome: EffectOutcome::Applied,
                        result: None,
                    }),
                    EffectDisposition::NotExecuted(EffectNotExecuted {
                        effect_id: effect("codec-interrupt-skipped-effect"),
                        reason: EffectNotExecutedReason::InterruptedBeforeStart,
                    }),
                ])
                .unwrap(),
            ),
        ];
        outcomes.extend(
            [
                ToolNotExecutedReason::AuthorizationDenied,
                ToolNotExecutedReason::ApprovalDenied,
                ToolNotExecutedReason::InterruptedBeforeStart,
                ToolNotExecutedReason::ProposalRejected {
                    message: "invalid arguments".to_owned(),
                },
            ]
            .into_iter()
            .map(|reason| CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome { reason })),
        );
        outcomes
    }

    fn mutation_record(operation: ManagedMutationOperation) -> ManagedMutationRecordV1 {
        let blob = |byte: u8| {
            CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([byte; 32]),
                12,
                "application/octet-stream",
                CasSensitivity::Workspace,
            )
            .unwrap()
        };
        let previous = blob(1);
        let proposed = blob(2);
        let mutation_id = id(
            &format!("codec-mutation-{}", operation.as_str()),
            WorkspaceMutationId::new,
        );
        let workspace_id = id("codec-workspace", WorkspaceId::new);
        let source = WorkspaceRelativePathV1::new("src/codec.rs").unwrap();
        let tool_intent = ToolIntentBindingV1::new(
            id("codec-mutation-session", SessionId::new),
            id("codec-mutation-turn", TurnId::new),
            id("codec-mutation-attempt", ModelAttemptId::new),
            id("codec-mutation-call", ToolCallId::new),
            IntentDigest::new("codec-mutation-intent").unwrap(),
            id("codec-mutation-effect", EffectId::new),
        );
        if operation == ManagedMutationOperation::Move {
            return ManagedMutationRecordV1::new_move(
                mutation_id,
                workspace_id,
                source,
                WorkspaceRelativePathV1::new("src/codec-moved.rs").unwrap(),
                ExpectedWorkspaceBaseV1::Existing {
                    identity: PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
                    content: previous.clone(),
                },
                previous,
                tool_intent,
            )
            .unwrap();
        }
        let (expected, proposed, backup) = match operation {
            ManagedMutationOperation::Create => {
                (ExpectedWorkspaceBaseV1::Absent, Some(proposed), None)
            }
            ManagedMutationOperation::Replace => (
                ExpectedWorkspaceBaseV1::Existing {
                    identity: PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
                    content: previous.clone(),
                },
                Some(proposed),
                Some(previous),
            ),
            ManagedMutationOperation::Delete => (
                ExpectedWorkspaceBaseV1::Existing {
                    identity: PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
                    content: previous.clone(),
                },
                None,
                Some(previous),
            ),
            ManagedMutationOperation::Move => unreachable!("Move returned above"),
        };
        ManagedMutationRecordV1::new(
            mutation_id,
            workspace_id,
            source,
            operation,
            expected,
            proposed,
            backup,
            tool_intent,
        )
        .unwrap()
    }

    #[test]
    fn current_recovery_codec_round_trips_runtime_events() {
        let (turn, attempt, call, approval, digest, proposal, intent) = fixtures();
        let hook_call = id("codec-hook-call", ToolCallId::new);
        let hook_intent = ToolIntent::new(
            hook_call.clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Hook,
                "codec-hook",
                id("codec-workspace", WorkspaceId::new),
            )
            .unwrap(),
            "hook.after_edit.v1",
            r#"{"schema_version":1,"event":"after_edit"}"#,
            vec!["workspace:read-only".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                id("codec-hook-effect", EffectId::new),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap();
        let mut events = vec![
            ReducerEvent::TurnStarted {
                turn_id: turn.clone(),
            },
            ReducerEvent::TurnInputAccepted {
                turn_id: turn.clone(),
            },
            ReducerEvent::ModelAttemptStarted {
                attempt_id: attempt.clone(),
            },
            ReducerEvent::ProviderTransportEnded {
                attempt_id: attempt.clone(),
            },
            ReducerEvent::AssistantItemCommitted {
                attempt_id: attempt.clone(),
                item: CommittedAssistantItem::new(
                    id("codec-assistant", AssistantItemId::new),
                    "codec response",
                )
                .unwrap(),
            },
            ReducerEvent::ToolProposalRecorded {
                attempt_id: attempt.clone(),
                proposal: proposal.clone(),
            },
            ReducerEvent::ToolIntentRecorded {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent: intent.clone(),
            },
            ReducerEvent::HookIntentRecorded {
                attempt_id: attempt.clone(),
                tool_call_id: hook_call,
                intent: hook_intent,
            },
            ReducerEvent::ToolProposalRejected {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                message: "invalid arguments".to_owned(),
            },
            ReducerEvent::ToolApprovalRequested {
                request_rules: Some(
                    vec![codepursuit_core::RequestRuleDigest {
                        directory: Some(WorkspaceRelativePathV1::new("pkg").unwrap()),
                        digest: [42; 32],
                    }]
                    .into(),
                ),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                approval_id: approval.clone(),
            },
            ReducerEvent::ToolEffectPrepared {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                effect_id: id("codec-prepared", EffectId::new),
            },
            ReducerEvent::ToolEffectExecutionStarted {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                effect_id: id("codec-started", EffectId::new),
            },
            ReducerEvent::TurnCommitStarted,
            ReducerEvent::TurnCommitted,
            ReducerEvent::TurnInterruptRequested,
            ReducerEvent::TurnInterrupted,
            ReducerEvent::TurnFailed { reason: None },
            ReducerEvent::TurnFailed {
                reason: Some(TurnFailureReason::ToolFeedbackLimit { limit: 16 }),
            },
            ReducerEvent::RecoveryRequired,
        ];
        events.extend(
            [
                ModelAttemptOutcome::Completed,
                ModelAttemptOutcome::Incomplete,
                ModelAttemptOutcome::Refused,
                ModelAttemptOutcome::Failed,
                ModelAttemptOutcome::Cancelled,
                ModelAttemptOutcome::OutcomeUnknown,
            ]
            .into_iter()
            .map(|outcome| ReducerEvent::ModelAttemptTerminalRecorded {
                attempt_id: attempt.clone(),
                outcome,
            }),
        );
        events.extend(
            [
                AuthorizationDecision::Allowed,
                AuthorizationDecision::Denied,
            ]
            .into_iter()
            .map(|decision| ReducerEvent::ToolAuthorizationResolved {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                decision,
            }),
        );
        events.extend(
            [
                ApprovalDecision::AllowOnce,
                ApprovalDecision::Deny,
                ApprovalDecision::StandingGrant,
            ]
            .into_iter()
            .map(|decision| ReducerEvent::ToolApprovalResolved {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                approval_id: approval.clone(),
                decision,
                rejection_note: (decision == ApprovalDecision::Deny)
                    .then(|| "Use the read-only command instead.".to_owned()),
            }),
        );
        events.extend(
            [
                EffectOutcome::Applied,
                EffectOutcome::Cancelled,
                EffectOutcome::TimedOut,
                EffectOutcome::Failed,
                EffectOutcome::OutcomeUnknown,
            ]
            .into_iter()
            .enumerate()
            .map(|(index, outcome)| ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                effect_id: id(&format!("codec-outcome-{index}"), EffectId::new),
                outcome,
                result: None,
            }),
        );
        events.extend(canonical_outcomes().into_iter().map(|outcome| {
            ReducerEvent::ToolOutcomeCommitted {
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                outcome,
            }
        }));

        for event in events {
            let encoded = encode_event(&event).unwrap();
            if matches!(&event, ReducerEvent::ToolApprovalResolved { .. }) {
                let mut missing_note: serde_json::Value = serde_json::from_str(&encoded).unwrap();
                missing_note["payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove("rejection_note");
                assert!(decode_event(&missing_note.to_string()).is_err());
            }
            if matches!(
                &event,
                ReducerEvent::ToolIntentRecorded { .. }
                    | ReducerEvent::HookIntentRecorded { .. }
                    | ReducerEvent::ToolProposalRejected { .. }
            ) {
                let encoded_value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
                assert!(
                    encoded_value["payload"].get("proposal").is_none(),
                    "{encoded}"
                );
            }
            assert_eq!(decode_event(&encoded).unwrap(), event, "{encoded}");
        }
    }

    #[test]
    fn assistant_continuation_codec_preserves_missing_and_empty_values() {
        let turn_id = id("codec-continuation-turn", TurnId::new);
        let attempt_id = id("codec-continuation-attempt", ModelAttemptId::new);

        let model = ProviderModelIdentity::new("private-model").unwrap();
        let empty = AssistantContinuation::new(String::new());
        assert!(empty.origin().is_none());
        for continuation in [
            None,
            Some(empty.clone()),
            Some(empty.with_origin([42; 32], model.clone())),
            Some(
                AssistantContinuation::new("private-signature".into())
                    .with_origin([42; 32], model.clone()),
            ),
        ] {
            let item = CommittedAssistantItem::new(
                id("codec-continuation-assistant", AssistantItemId::new),
                "visible response",
            )
            .unwrap()
            .with_continuation(continuation);
            let event = ReducerEvent::AssistantItemCommitted {
                attempt_id: attempt_id.clone(),
                item: item.clone(),
            };
            let encoded_event = encode_event(&event).unwrap();
            let event_payload: serde_json::Value = serde_json::from_str(&encoded_event).unwrap();
            assert_eq!(decode_event(&encoded_event).unwrap(), event);

            let entry = SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                assistant_item_id: item.assistant_item_id().clone(),
                text: item.text().to_owned(),
                continuation: item.continuation().cloned(),
            };
            let encoded_ledger = encode_ledger(&entry).unwrap();
            let ledger_payload: serde_json::Value = serde_json::from_str(&encoded_ledger).unwrap();
            assert_eq!(
                decode_ledger(&encoded_ledger, &ProposalMap::new()).unwrap(),
                entry
            );
            let stored = event_payload["payload"].get("continuation");
            assert_eq!(stored, ledger_payload["payload"].get("continuation"));
            if let Some(value) = item.continuation() {
                let stored = stored.unwrap();
                assert_eq!(stored["value"], value.as_str());
                if value.origin().is_some() {
                    assert_eq!(stored["origin"]["connection_sha256"], "2a".repeat(32));
                    assert_eq!(stored["origin"]["model"], model.as_str());
                } else {
                    assert!(stored.get("origin").is_none());
                }
                let debug = format!("{:?}", StoredAssistantContinuationV1::from(value));
                assert!(!debug.contains("private-signature"));
                assert!(!debug.contains(model.as_str()));
            } else {
                assert!(stored.is_none());
            }
        }
    }

    #[test]
    fn assistant_continuation_codec_rejects_invalid_private_data_without_echoing_it() {
        let secret = "private-signature";
        let mut event = serde_json::json!({
            "kind": "AssistantItemCommitted",
            "payload": {
                "attempt_id": "attempt",
                "assistant_item_id": "item",
                "text": "visible",
            },
        });
        let mut ledger = event.clone();
        ledger["kind"] = "FinalAssistantItemCommitted".into();
        ledger["payload"]["turn_id"] = "turn".into();
        for invalid in [
            serde_json::json!(secret),
            serde_json::Value::Null,
            serde_json::json!({"value": secret, "origin": null}),
            serde_json::json!({
                "value": secret,
                "origin": {"connection_sha256": "01".repeat(32), "model": secret.repeat(40)},
            }),
            serde_json::json!({
                "value": secret,
                "origin": {"connection_sha256": secret, "model": "model"},
            }),
            serde_json::json!({"value": secret, "origin": {"model": "model"}}),
        ] {
            event["payload"]["continuation"] = invalid.clone();
            ledger["payload"]["continuation"] = invalid;
            for error in [
                decode_event(&event.to_string()).unwrap_err(),
                decode_ledger(&ledger.to_string(), &ProposalMap::new()).unwrap_err(),
            ] {
                assert!(!format!("{error:?} {error}").contains(secret));
            }
        }
    }

    #[test]
    fn current_ledger_codec_round_trips_every_entry_and_leaf_branch() {
        let (turn, attempt, call, approval, digest, proposal, intent) = fixtures();
        let mut entries = vec![
            SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn.clone(),
                source: TurnInputSource::User,
                input: "codec input".to_owned(),
                attachments: Vec::new(),
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                assistant_item_id: id("codec-ledger-assistant", AssistantItemId::new),
                text: "codec response".to_owned(),
                continuation: None,
            },
            SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                rejection: ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 262_699,
                    limit_bytes: 262_144,
                },
            },
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                proposal: proposal.clone(),
                intent,
            },
        ];
        entries.push(SemanticLedgerEntry::ToolProposalRejected {
            turn_id: turn.clone(),
            attempt_id: attempt.clone(),
            tool_call_id: call.clone(),
            proposal,
            message: "invalid arguments".to_owned(),
        });
        entries.extend(
            [
                ApprovalDecision::AllowOnce,
                ApprovalDecision::Deny,
                ApprovalDecision::StandingGrant,
            ]
            .into_iter()
            .map(|decision| SemanticLedgerEntry::ApprovalResolved {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                approval_id: approval.clone(),
                decision,
                rejection_note: (decision == ApprovalDecision::Deny)
                    .then(|| "Use the read-only command instead.".to_owned()),
            }),
        );
        entries.extend(canonical_outcomes().into_iter().map(|outcome| {
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: digest.clone(),
                outcome,
            }
        }));

        let mut proposals = ProposalMap::new();
        let proposal = entries
            .iter()
            .find_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolIntentRecorded { proposal, .. }
                | SemanticLedgerEntry::ToolProposalRejected { proposal, .. } => {
                    Some(proposal.clone())
                }
                _ => None,
            })
            .expect("tool proposal");
        proposals.insert((attempt, call), proposal);

        for entry in entries {
            let encoded = encode_ledger(&entry).unwrap();
            if matches!(&entry, SemanticLedgerEntry::ApprovalResolved { .. }) {
                let mut missing_note: serde_json::Value = serde_json::from_str(&encoded).unwrap();
                missing_note["payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove("rejection_note");
                assert!(decode_ledger(&missing_note.to_string(), &proposals).is_err());
            }
            if matches!(
                &entry,
                SemanticLedgerEntry::CanonicalToolIntentRecorded { .. }
                    | SemanticLedgerEntry::ToolProposalRejected { .. }
            ) {
                let encoded_value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
                assert!(
                    encoded_value["payload"].get("proposal").is_none(),
                    "{encoded}"
                );
            }
            assert_eq!(
                decode_ledger(&encoded, &proposals).unwrap(),
                entry,
                "{encoded}"
            );
        }
    }

    #[test]
    fn user_input_attachment_codec_round_trips_and_reads_legacy_payloads() {
        let turn_id = id("codec-attachment-turn", TurnId::new);
        let attachment = InputAttachment::new_with_range(
            WorkspaceRelativePathV1::new("src/main.rs").unwrap().into(),
            Some(codepursuit_core::InputAttachmentLineRange::new(4, 7).unwrap()),
            CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([7; 32]),
                4,
                "text/plain",
                CasSensitivity::Workspace,
            )
            .unwrap(),
        )
        .unwrap();
        let local_attachment = InputAttachment::new(
            InputAttachmentPath::new("/tmp/codepursuit/attachments/main.rs").unwrap(),
            CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([8; 32]),
                4,
                "text/plain",
                CasSensitivity::Workspace,
            )
            .unwrap(),
        )
        .unwrap();
        let entry = SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: "inspect this".to_owned(),
            attachments: vec![attachment, local_attachment],
        };
        let encoded = encode_ledger(&entry).unwrap();
        let decoded = decode_ledger(&encoded, &ProposalMap::new()).unwrap();
        assert_eq!(decoded, entry);

        let empty = encode_ledger(&SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: "legacy shape".to_owned(),
            attachments: Vec::new(),
        })
        .unwrap();
        let empty_value: serde_json::Value = serde_json::from_str(&empty).unwrap();
        assert!(empty_value["payload"].get("attachments").is_none());

        let mut legacy: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        legacy["payload"]
            .as_object_mut()
            .unwrap()
            .remove("attachments");
        assert_eq!(
            decode_ledger(&legacy.to_string(), &ProposalMap::new()).unwrap(),
            SemanticLedgerEntry::UserInputAccepted {
                turn_id,
                source: TurnInputSource::User,
                input: "inspect this".to_owned(),
                attachments: Vec::new(),
            }
        );
    }

    #[test]
    fn current_recovery_codec_round_trips_managed_mutation_shapes() {
        for operation in [
            ManagedMutationOperation::Create,
            ManagedMutationOperation::Replace,
            ManagedMutationOperation::Delete,
            ManagedMutationOperation::Move,
        ] {
            let event = ReducerEvent::WorkspaceMutationPrepared {
                record: Box::new(mutation_record(operation)),
            };
            let encoded = encode_event(&event).unwrap();
            assert_eq!(decode_event(&encoded).unwrap(), event);

            let mut unknown: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            unknown["payload"]["record"]["future_field"] = serde_json::json!(true);
            assert!(decode_event(&unknown.to_string()).is_err());
        }
    }

    #[test]
    fn current_recovery_codec_round_trips_mutation_lifecycle() {
        let mutation_id = id("codec-v3-mutation", WorkspaceMutationId::new);
        let mut events = vec![
            ReducerEvent::WorkspaceMutationApplied {
                mutation_id: mutation_id.clone(),
            },
            ReducerEvent::WorkspaceMutationFinalized {
                mutation_id: mutation_id.clone(),
            },
        ];
        events.extend(
            [ManagedMutationConflictReason::ExpectedBaseChanged]
                .into_iter()
                .map(|reason| ReducerEvent::WorkspaceMutationConflictRecorded {
                    mutation_id: mutation_id.clone(),
                    reason,
                }),
        );
        events.extend(
            [
                ManagedMutationRecoveryReason::AtomicPublicationOutcomeUnknown,
                ManagedMutationRecoveryReason::DirectoryDurabilityUnknown,
                ManagedMutationRecoveryReason::NamespaceChanged,
                ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
            ]
            .into_iter()
            .map(|reason| ReducerEvent::WorkspaceMutationRecoveryRequired {
                mutation_id: mutation_id.clone(),
                reason,
            }),
        );
        for event in events {
            let encoded = encode_event(&event).unwrap();
            assert_eq!(decode_event(&encoded).unwrap(), event);

            let mut unknown: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            unknown["payload"]["future_field"] = serde_json::json!(true);
            assert!(decode_event(&unknown.to_string()).is_err());
        }
        assert!(decode_event(
            r#"{"kind":"FutureMutationLifecycle","payload":{"mutation_id":"codec-v3-mutation"}}"#,
        )
        .is_err());

        let conflict = encode_event(&ReducerEvent::WorkspaceMutationConflictRecorded {
            mutation_id: mutation_id.clone(),
            reason: ManagedMutationConflictReason::ExpectedBaseChanged,
        })
        .unwrap();
        assert_eq!(
            conflict,
            r#"{"kind":"WorkspaceMutationConflictRecorded","payload":{"mutation_id":"codec-v3-mutation","reason":"ExpectedBaseChanged"}}"#
        );
        let mut unknown_conflict: serde_json::Value = serde_json::from_str(&conflict).unwrap();
        unknown_conflict["payload"]["reason"] = serde_json::json!("FutureConflictReason");
        assert!(decode_event(&unknown_conflict.to_string()).is_err());

        let recovery = encode_event(&ReducerEvent::WorkspaceMutationRecoveryRequired {
            mutation_id,
            reason: ManagedMutationRecoveryReason::DirectoryDurabilityUnknown,
        })
        .unwrap();
        assert_eq!(
            recovery,
            r#"{"kind":"WorkspaceMutationRecoveryRequired","payload":{"mutation_id":"codec-v3-mutation","reason":"DirectoryDurabilityUnknown"}}"#
        );
        let mut unknown_recovery: serde_json::Value = serde_json::from_str(&recovery).unwrap();
        unknown_recovery["payload"]["reason"] = serde_json::json!("FutureRecoveryReason");
        assert!(decode_event(&unknown_recovery.to_string()).is_err());
    }

    #[test]
    fn dispatch_not_started_codec_preserves_bounded_reasons_and_rejects_oversize() {
        let attempt_id = id("codec-not-started-attempt", ModelAttemptId::new);
        for (reason, truncated) in [
            (String::new(), false),
            ("x".repeat(1024), false),
            ("x".repeat(1022), true),
        ] {
            let event = ReducerEvent::ProviderDispatchNotStartedRecorded {
                attempt_id: attempt_id.clone(),
                dispatch_not_started: ProviderDispatchNotStarted::new(reason, truncated).unwrap(),
            };
            let encoded = encode_event(&event).unwrap();
            assert_eq!(decode_event(&encoded).unwrap(), event);

            let mut unknown: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            unknown["payload"]["unexpected"] = serde_json::json!(true);
            assert!(decode_event(&unknown.to_string()).is_err());
        }

        let invalid = serde_json::json!({
            "kind": "ProviderDispatchNotStartedRecorded",
            "payload": {
                "attempt_id": attempt_id.as_str(),
                "reason": "界".repeat(342),
                "truncated": true,
            },
        });
        assert!(decode_event(&invalid.to_string()).is_err());
        let mut missing = invalid;
        missing["payload"]["reason"] = serde_json::json!("");
        missing["payload"]
            .as_object_mut()
            .unwrap()
            .remove("truncated");
        assert!(decode_event(&missing.to_string()).is_err());
    }

    #[test]
    fn provider_continuation_codec_round_trips_private_events_strictly() {
        const INPUT_SECRET: &str = "synthetic-private-original-body";
        const TOKEN_SECRET: &str = "synthetic-private-continuation-token";
        let input = format!("{{\"request\":\"{INPUT_SECRET}\",\"unicode\":\"甲\"}}");
        let checkpoint = format!("{{\"token\":\"{TOKEN_SECRET}\",\"parts\":[\"é\"]}}");
        let first_attempt = id("continuation-first", ModelAttemptId::new);
        let next_attempt = id("continuation-next", ModelAttemptId::new);
        let first_offer = ReducerEvent::ProviderContinuationOffered {
            attempt_id: first_attempt.clone(),
            offer: ProviderContinuationOffer {
                original_input: Some(ProviderContinuationInput::new(input.clone()).unwrap()),
                checkpoint: ProviderContinuationCheckpoint::new(checkpoint.clone()).unwrap(),
            },
        };
        let next_offer = ReducerEvent::ProviderContinuationOffered {
            attempt_id: next_attempt.clone(),
            offer: ProviderContinuationOffer {
                original_input: None,
                checkpoint: ProviderContinuationCheckpoint::new(checkpoint.clone()).unwrap(),
            },
        };
        let selection = ReducerEvent::ProviderContinuationSelected {
            attempt_id: next_attempt,
            checkpoint_attempt_id: first_attempt,
        };
        let cases = [
            (
                first_offer,
                serde_json::json!({
                    "kind":"ProviderContinuationOffered",
                    "payload":{
                        "attempt_id":"continuation-first",
                        "offer":{"original_input":input,"checkpoint":checkpoint.clone()}
                    }
                }),
            ),
            (
                next_offer,
                serde_json::json!({
                    "kind":"ProviderContinuationOffered",
                    "payload":{
                        "attempt_id":"continuation-next",
                        "offer":{"original_input":null,"checkpoint":checkpoint}
                    }
                }),
            ),
            (
                selection,
                serde_json::json!({
                    "kind":"ProviderContinuationSelected",
                    "payload":{
                        "attempt_id":"continuation-next",
                        "checkpoint_attempt_id":"continuation-first"
                    }
                }),
            ),
        ];
        for (event, expected) in cases {
            assert!(event.durable_event().is_none());
            let debug = format!("{event:?} {:?}", StoredReducerEvent::from(&event));
            assert!(!debug.contains(INPUT_SECRET));
            assert!(!debug.contains(TOKEN_SECRET));
            let encoded = encode_event(&event).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
                expected
            );
            assert_eq!(decode_event(&encoded).unwrap(), event);

            let mut unknown: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            unknown["payload"]["unexpected"] = true.into();
            assert!(decode_event(&unknown.to_string()).is_err());
        }

        let offer = serde_json::json!({
            "kind":"ProviderContinuationOffered",
            "payload":{
                "attempt_id":"continuation-first",
                "offer":{"original_input":"input","checkpoint":"checkpoint"}
            }
        });
        let mut unknown = offer.clone();
        unknown["payload"]["offer"]["unexpected"] = true.into();
        assert!(decode_event(&unknown.to_string()).is_err());
        for field in ["original_input", "checkpoint"] {
            let mut missing = offer.clone();
            missing["payload"]["offer"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(decode_event(&missing.to_string()).is_err(), "{field}");
        }
    }

    #[test]
    fn provider_continuation_codec_applies_opaque_byte_limits_after_json_decoding() {
        let limit = codepursuit_core::MAX_PROVIDER_CONTINUATION_BYTES;
        for field in ["original_input", "checkpoint"] {
            let mut event = serde_json::json!({
                "kind":"ProviderContinuationOffered",
                "payload":{
                    "attempt_id":"continuation-boundary",
                    "offer":{"original_input":"input","checkpoint":"checkpoint"}
                }
            });
            event["payload"]["offer"][field] = "".into();
            assert!(decode_event(&event.to_string()).is_err(), "empty {field}");

            // The outer SQLite JSON escapes each quote; only the decoded private
            // container, not the outer representation, has the 16 MiB limit.
            event["payload"]["offer"][field] = "\"".repeat(limit).into();
            let encoded = event.to_string();
            assert!(encoded.len() > limit);
            let ReducerEvent::ProviderContinuationOffered { offer, .. } =
                decode_event(&encoded).unwrap()
            else {
                panic!("the private offer must decode");
            };
            let decoded = match field {
                "original_input" => offer.original_input.as_ref().unwrap().as_str(),
                "checkpoint" => offer.checkpoint.as_str(),
                _ => unreachable!(),
            };
            assert_eq!(decoded.len(), limit);
            assert!(decoded.bytes().all(|byte| byte == b'"'));
            drop(encoded);

            event["payload"]["offer"][field] = "x".repeat(limit + 1).into();
            assert!(
                decode_event(&event.to_string()).is_err(),
                "oversized {field}"
            );
        }
    }

    #[test]
    fn provider_output_codec_round_trips_private_body_and_validates_metadata() {
        let attempt_id = id("observed-attempt", ModelAttemptId::new);
        let turn_id = id("observed-turn", TurnId::new);
        let item_id = id("observed-item", AssistantItemId::new);
        let observation = ProviderOutputObservation::new(
            vec![ObservedAssistantItem::new(item_id, "café", 10).unwrap()],
            1,
            7,
        )
        .unwrap();
        let event = ReducerEvent::ProviderOutputObserved {
            attempt_id: attempt_id.clone(),
            observation: observation.clone(),
        };
        let encoded = encode_event(&event).unwrap();
        assert!(decode_event(&encoded).unwrap() == event);
        let entry = SemanticLedgerEntry::ProviderOutputObserved {
            turn_id,
            attempt_id,
            observation: observation.metadata(),
        };
        let ledger = encode_ledger(&entry).unwrap();
        assert!(!ledger.contains("café"));
        assert_eq!(decode_ledger(&ledger, &ProposalMap::new()).unwrap(), entry);

        let mut invalid: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        invalid["payload"]["observation"]["items"][0]["observed_bytes"] = 1.into();
        assert!(decode_event(&invalid.to_string()).is_err());
        let mut invalid: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        invalid["payload"]["observation"]["items"][0]["unexpected"] = true.into();
        assert!(decode_event(&invalid.to_string()).is_err());
        let mut invalid: serde_json::Value = serde_json::from_str(&ledger).unwrap();
        invalid["payload"]["observation"]["items"][0]["retained_bytes"] = 0.into();
        assert!(decode_ledger(&invalid.to_string(), &ProposalMap::new()).is_err());
    }

    fn request_models(reported: Option<&str>) -> ProviderRequestModels {
        ProviderRequestModels::new(
            ProviderModelIdentity::new("private-requested-a").unwrap(),
            reported.map(|model| ProviderModelIdentity::new(model).unwrap()),
        )
    }

    #[test]
    fn terminal_models_round_trip_without_usage_and_stay_out_of_debug() {
        for reported in [None, Some("untrusted-reported-b")] {
            let event = ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: id("model-attempt", ModelAttemptId::new),
                terminal: ProviderTerminal::completed().with_models(request_models(reported)),
            };
            let encoded = encode_event(&event).unwrap();
            let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            let models = &value["payload"]["models"];
            assert_eq!(models["requested"], "private-requested-a");
            assert_eq!(
                models.get("reported"),
                reported.map(serde_json::Value::from).as_ref()
            );
            assert_eq!(decode_event(&encoded).unwrap(), event);
            assert!(event.durable_event().is_none());
            let debug = format!("{event:?} {:?}", StoredReducerEvent::from(&event));
            assert!(!debug.contains("private-requested-a"));
            assert!(!debug.contains("untrusted-reported-b"));
        }
    }

    #[test]
    fn model_records_reject_malformed_data_without_echoing_private_text() {
        use serde_json::json;
        let secret = "untrusted-model";
        let mut event = json!({
            "kind": "ProviderTerminalDetailRecorded",
            "payload": {"attempt_id": "request", "terminal": {"kind": "Completed"}},
        });
        for invalid in [
            json!(null),
            json!(secret),
            json!([secret, "other"]),
            json!({"reported": secret}),
            json!({"requested": " ", "reported": secret}),
            json!({"requested": secret, "reported": null}),
            json!({"requested": secret, "reported": secret.repeat(40)}),
            json!({"requested": secret, (secret): true}),
        ] {
            event["payload"]["models"] = invalid;
            let error = decode_event(&event.to_string()).unwrap_err();
            assert!(!format!("{error:?} {error}").contains(secret));
        }

        let mut entry = json!({
            "kind": "ContextSummaryCommitted",
            "payload": {"context_epoch": 1, "covered_ledger_entries": 1, "text": "summary",
                        "usage": [], "elapsed_millis": null},
        });
        for invalid in [
            json!(null),
            json!({"models": {"requested": secret}}),
            json!({"attempt_id": " ", "models": {"requested": secret}}),
            json!({"attempt_id": "request"}),
            json!({"attempt_id": "request", "models": [secret]}),
        ] {
            entry["payload"]["request_models"] = invalid;
            let error = decode_ledger(&entry.to_string(), &ProposalMap::new()).unwrap_err();
            assert!(!format!("{error:?} {error}").contains(secret));
        }
    }

    #[test]
    fn provider_terminal_service_tier_codec_preserves_shape_and_validates_input() {
        let attempt_id = id("tier-codec", ModelAttemptId::new);
        let legacy = ReducerEvent::ProviderTerminalDetailRecorded {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        };
        let encoded_legacy = encode_event(&legacy).unwrap();
        assert_eq!(
            encoded_legacy,
            r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"tier-codec","terminal":{"kind":"Completed"}}}"#
        );
        assert_eq!(decode_event(&encoded_legacy).unwrap(), legacy);

        let observed = ReducerEvent::ProviderTerminalDetailRecorded {
            attempt_id,
            terminal: ProviderTerminal::completed()
                .with_service_tier(ProviderServiceTier::new("future_Tier-9").unwrap()),
        };
        let encoded = encode_event(&observed).unwrap();
        assert_eq!(
            encoded,
            r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"tier-codec","terminal":{"kind":"Completed"},"service_tier":"future_Tier-9"}}"#
        );
        assert_eq!(decode_event(&encoded).unwrap(), observed);

        let mut value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        for invalid in ["", "bad value", "fast/slow", "é", "a\n"] {
            value["payload"]["service_tier"] = invalid.into();
            let error = decode_event(&value.to_string()).unwrap_err();
            assert!(
                error.to_string().contains("provider_service_tier"),
                "{invalid:?}"
            );
        }
        value["payload"]["service_tier"] = "a".repeat(65).into();
        assert!(decode_event(&value.to_string()).is_err());
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(7),
            serde_json::json!({}),
            serde_json::json!([]),
        ] {
            value["payload"]["service_tier"] = invalid;
            assert!(decode_event(&value.to_string()).is_err());
        }
    }

    #[test]
    fn provider_terminal_speed_codec_preserves_old_shapes_and_validates_input() {
        let old_attempt_id = id("tier-codec", ModelAttemptId::new);
        for (encoded, tier) in [
            (
                r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"tier-codec","terminal":{"kind":"Completed"}}}"#,
                None,
            ),
            (
                r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"tier-codec","terminal":{"kind":"Completed"},"service_tier":"future_Tier-9"}}"#,
                Some("future_Tier-9"),
            ),
        ] {
            let mut terminal = ProviderTerminal::completed();
            if let Some(tier) = tier {
                terminal = terminal.with_service_tier(ProviderServiceTier::new(tier).unwrap());
            }
            let legacy = ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: old_attempt_id.clone(),
                terminal,
            };
            assert_eq!(decode_event(encoded).unwrap(), legacy);
            assert_eq!(encode_event(&legacy).unwrap(), encoded);
        }

        let attempt_id = id("speed-codec", ModelAttemptId::new);
        let observed = ReducerEvent::ProviderTerminalDetailRecorded {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed()
                .with_speed(ProviderSpeed::new("Future_9-speed").unwrap()),
        };
        let encoded = encode_event(&observed).unwrap();
        assert_eq!(
            encoded,
            r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"speed-codec","terminal":{"kind":"Completed"},"speed":"Future_9-speed"}}"#
        );
        assert_eq!(decode_event(&encoded).unwrap(), observed);

        let both = ReducerEvent::ProviderTerminalDetailRecorded {
            attempt_id,
            terminal: ProviderTerminal::completed()
                .with_service_tier(ProviderServiceTier::new("priority").unwrap())
                .with_speed(ProviderSpeed::new("standard").unwrap()),
        };
        let encoded_both = encode_event(&both).unwrap();
        assert_eq!(
            encoded_both,
            r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"speed-codec","terminal":{"kind":"Completed"},"service_tier":"priority","speed":"standard"}}"#
        );
        assert_eq!(decode_event(&encoded_both).unwrap(), both);

        let mut value: serde_json::Value = serde_json::from_str(&encoded_both).unwrap();
        value["payload"]["speed"] = "x".repeat(64).into();
        let decoded = decode_event(&value.to_string()).unwrap();
        let ReducerEvent::ProviderTerminalDetailRecorded { terminal, .. } = decoded else {
            panic!("expected provider terminal detail");
        };
        assert_eq!(terminal.speed().unwrap().as_str(), "x".repeat(64));
        assert_eq!(terminal.service_tier().unwrap().as_str(), "priority");
        for invalid in ["", "bad value", "fast/slow", "é", "a\n"] {
            value["payload"]["speed"] = invalid.into();
            let error = decode_event(&value.to_string()).unwrap_err();
            assert!(error.to_string().contains("provider_speed"), "{invalid:?}");
        }
        value["payload"]["speed"] = "a".repeat(65).into();
        assert!(decode_event(&value.to_string()).is_err());
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(7),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!(true),
        ] {
            value["payload"]["speed"] = invalid;
            assert!(decode_event(&value.to_string()).is_err());
        }
    }

    #[test]
    fn provider_retry_codec_round_trips_attempt_identity_and_advice() {
        let cases = [
            (
                "retry-codec-old",
                None,
                r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"retry-codec-old","terminal":{"kind":"Failed","payload":{"class":"Overload","code":"http_503","message":"unavailable"}}}}"#,
            ),
            (
                "retry-codec-default",
                Some(None),
                r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"retry-codec-default","terminal":{"kind":"Failed","payload":{"class":"Overload","code":"http_503","message":"unavailable","retry_advice":{}}}}}"#,
            ),
            (
                "retry-codec-dated",
                Some(Some(1_800_000_000_123)),
                r#"{"kind":"ProviderTerminalDetailRecorded","payload":{"attempt_id":"retry-codec-dated","terminal":{"kind":"Failed","payload":{"class":"Overload","code":"http_503","message":"unavailable","retry_advice":{"not_before_unix_ms":1800000000123}}}}}"#,
            ),
        ];
        for (label, advice, expected) in cases {
            let mut error =
                SafeProviderError::new(ProviderFailureClass::Overload, "http_503", "unavailable")
                    .unwrap();
            if let Some(not_before_unix_ms) = advice {
                error = error.with_retry_advice(ProviderRetryAdvice::new(not_before_unix_ms));
            }
            let event = ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: id(label, ModelAttemptId::new),
                terminal: ProviderTerminal::failed(error),
            };
            let encoded = encode_event(&event).unwrap();
            assert_eq!(encoded, expected);
            assert_eq!(decode_event(&encoded).unwrap(), event);
        }

        let event = ReducerEvent::ProviderRetryScheduled {
            attempt_id: id("retry-codec-dated", ModelAttemptId::new),
            retry_at_unix_ms: 1_800_000_000_456,
        };
        let encoded = encode_event(&event).unwrap();
        assert_eq!(
            encoded,
            r#"{"kind":"ProviderRetryScheduled","payload":{"attempt_id":"retry-codec-dated","retry_at_unix_ms":1800000000456}}"#
        );
        assert_eq!(decode_event(&encoded).unwrap(), event);
    }

    #[test]
    fn provider_retry_schedule_survives_reopen_on_original_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("provider-retry.db");
        let session_id = id("retry-reopen-session", SessionId::new);
        let turn_id = id("retry-reopen-turn", TurnId::new);
        let first_attempt = id("retry-reopen-first", ModelAttemptId::new);
        let second_attempt = id("retry-reopen-second", ModelAttemptId::new);
        let retry_at_unix_ms = 1_800_000_000_456;
        let first_terminal = ProviderTerminal::failed(
            SafeProviderError::new(ProviderFailureClass::Overload, "http_503", "unavailable")
                .unwrap()
                .with_retry_advice(ProviderRetryAdvice::new(Some(1_800_000_000_123))),
        )
        .with_service_tier(ProviderServiceTier::new("priority").unwrap())
        .with_speed(ProviderSpeed::new("standard").unwrap());
        let second_terminal = ProviderTerminal::failed(
            SafeProviderError::new(
                ProviderFailureClass::Overload,
                "http_503",
                "still unavailable",
            )
            .unwrap(),
        );
        let first_usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(5),
            Some(2),
            Some(2),
            None,
            Some(7),
        )
        .unwrap()
        .with_cache_creation_input_tokens(Some(3))
        .unwrap();
        let commit = |journal: &mut SqliteRuntimeJournal,
                      command: &str,
                      action: ReducerAction,
                      ledger: Vec<SemanticLedgerEntry>| {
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
        };
        let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
        commit(
            &mut journal,
            "retry-start-turn",
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn_id.clone(),
                source: TurnInputSource::User,
                input: "finish the task".to_owned(),
                attachments: Vec::new(),
            }],
        );
        commit(
            &mut journal,
            "retry-start-first",
            ReducerAction::StartModelAttempt {
                attempt_id: first_attempt.clone(),
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "retry-fail-first",
            ReducerAction::RecordProviderBatch {
                attempt_id: first_attempt.clone(),
                continuation_offer: None,
                observation: None,
                assistant_items: Vec::new(),
                proposals: Vec::new(),
                usage: vec![first_usage.clone()],
                diagnostics: Vec::new(),
                terminal: first_terminal.clone(),
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "retry-schedule",
            ReducerAction::ScheduleProviderRetry {
                attempt_id: first_attempt.clone(),
                retry_at_unix_ms,
            },
            Vec::new(),
        );
        drop(journal);

        let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
        let turn = reopened.projection().current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.terminal(), None);
        assert_eq!(turn.attempts().len(), 1);
        let first = &turn.attempts()[0];
        assert_eq!(first.id(), &first_attempt);
        assert_eq!(first.outcome(), Some(ModelAttemptOutcome::Failed));
        assert_eq!(first.terminal_detail(), Some(&first_terminal));
        assert_eq!(
            first.terminal_detail().unwrap().speed().unwrap().as_str(),
            "standard"
        );
        assert_eq!(first.usage(), std::slice::from_ref(&first_usage));
        assert_eq!(first.usage()[0].cache_creation_input_tokens(), Some(3));
        assert!(first.transport_ended());
        assert_eq!(first.retry_at_unix_ms(), Some(retry_at_unix_ms));
        let scheduled = reopened
            .records()
            .iter()
            .flat_map(|record| record.events())
            .find(|record| matches!(record.event(), ReducerEvent::ProviderRetryScheduled { .. }))
            .unwrap();
        assert_eq!(
            scheduled.event(),
            &ReducerEvent::ProviderRetryScheduled {
                attempt_id: first_attempt.clone(),
                retry_at_unix_ms,
            }
        );
        assert!(scheduled.durable_event_envelope().is_none());
        assert_eq!(
            &reopened.replay().unwrap().projection,
            reopened.projection()
        );

        commit(
            &mut reopened,
            "retry-start-second",
            ReducerAction::StartModelAttempt {
                attempt_id: second_attempt.clone(),
            },
            Vec::new(),
        );
        commit(
            &mut reopened,
            "retry-fail-second",
            ReducerAction::RecordProviderBatch {
                attempt_id: second_attempt.clone(),
                continuation_offer: None,
                observation: None,
                assistant_items: Vec::new(),
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: second_terminal.clone(),
            },
            Vec::new(),
        );
        commit(
            &mut reopened,
            "retry-fail-turn",
            ReducerAction::FailTurn { reason: None },
            Vec::new(),
        );
        drop(reopened);

        let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
        let turn = reopened.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 2);
        assert_eq!(turn.attempts()[0].id(), &first_attempt);
        assert_eq!(turn.attempts()[0].terminal_detail(), Some(&first_terminal));
        assert_eq!(
            turn.attempts()[0].usage(),
            std::slice::from_ref(&first_usage)
        );
        assert_eq!(
            turn.attempts()[0].retry_at_unix_ms(),
            Some(retry_at_unix_ms)
        );
        assert_eq!(turn.attempts()[1].id(), &second_attempt);
        assert_eq!(turn.attempts()[1].terminal_detail(), Some(&second_terminal));
        assert_eq!(turn.attempts()[1].terminal_detail().unwrap().speed(), None);
        assert_eq!(turn.attempts()[1].retry_at_unix_ms(), None);
        assert_eq!(
            &reopened.replay().unwrap().projection,
            reopened.projection()
        );
    }

    #[test]
    fn current_recovery_codec_round_trips_provider_attempt_facts() {
        let attempt_id = id("codec-v4-attempt", ModelAttemptId::new);
        let response_rejection = ResponseRejection::ReplayCapacityExceeded {
            actual_bytes: 262_699,
            limit_bytes: 262_144,
        };
        let mut terminals = vec![
            ProviderTerminal::completed(),
            ProviderTerminal::incomplete("max output tokens reached").unwrap(),
            ProviderTerminal::refused("content policy").unwrap(),
            ProviderTerminal::not_dispatched(),
            ProviderTerminal::provider_confirmed_cancelled(),
            ProviderTerminal::abnormal_eof(),
            ProviderTerminal::local_transport_abort(),
            ProviderTerminal::unconfirmed_cancellation(),
            ProviderTerminal::unknown_lifecycle("future terminal state").unwrap(),
        ];
        terminals.extend(
            [
                ProviderFailureClass::Transport,
                ProviderFailureClass::Authentication,
                ProviderFailureClass::RateLimit,
                ProviderFailureClass::QuotaOrBilling,
                ProviderFailureClass::Overload,
                ProviderFailureClass::InvalidRequest,
                ProviderFailureClass::ContentOrSafetyFilter,
                ProviderFailureClass::UnsupportedCapability,
                ProviderFailureClass::ProviderError,
            ]
            .into_iter()
            .map(|class| {
                ProviderTerminal::failed(
                    SafeProviderError::new(class, "safe_code", "safe message").unwrap(),
                )
            }),
        );
        let mut events = terminals
            .into_iter()
            .map(|terminal| ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: attempt_id.clone(),
                terminal,
            })
            .collect::<Vec<_>>();
        events.extend(
            [
                ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Provisional,
                    Some(10),
                    Some(2),
                    Some(3),
                    Some(1),
                    Some(12),
                )
                .unwrap(),
                ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(20),
                    Some(4),
                    None,
                    None,
                    Some(24),
                )
                .unwrap(),
                ProviderUsage::new(
                    UsageSource::LocalEstimate,
                    UsageFinality::Provisional,
                    None,
                    Some(7),
                    None,
                    None,
                    None,
                )
                .unwrap(),
            ]
            .into_iter()
            .map(|usage| ReducerEvent::ProviderUsageRecorded {
                attempt_id: attempt_id.clone(),
                usage,
            }),
        );
        events.extend(
            [
                ProviderDiagnosticDisposition::Informational,
                ProviderDiagnosticDisposition::IgnoredOptional,
                ProviderDiagnosticDisposition::RejectedUnsafe,
            ]
            .into_iter()
            .map(|disposition| ReducerEvent::ProviderDiagnosticRecorded {
                attempt_id: attempt_id.clone(),
                diagnostic: ProviderDiagnostic::new("future.event", disposition).unwrap(),
            }),
        );
        events.push(ReducerEvent::ProviderResponseRejectionRecorded {
            attempt_id: attempt_id.clone(),
            rejection: response_rejection,
        });
        let failed_usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(321),
            Some(12),
            Some(21),
            None,
            Some(333),
        )
        .unwrap();
        events.extend(
            [
                ContextCompactionRejection::AbnormalTerminal,
                ContextCompactionRejection::ToolCallsProposed,
                ContextCompactionRejection::EmptySummary,
                ContextCompactionRejection::SummaryTooLarge,
                ContextCompactionRejection::CandidateContextBudgetExceeded,
                ContextCompactionRejection::ResponseRejected(response_rejection),
            ]
            .into_iter()
            .enumerate()
            .map(
                |(index, rejection)| ReducerEvent::FailedContextCompactionRecorded {
                    attempt_id: id(
                        &format!("codec-failed-compaction-{index}"),
                        ModelAttemptId::new,
                    ),
                    models: None,
                    rejection,
                    usage: if index == 1 {
                        Vec::new()
                    } else {
                        vec![failed_usage.clone()]
                    },
                    elapsed_millis: Some(37),
                },
            ),
        );

        for event in events {
            let encoded = encode_event(&event).unwrap();
            assert_eq!(decode_event(&encoded).unwrap(), event, "{encoded}");
            let mut unknown: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            unknown["payload"]["future_field"] = serde_json::json!(true);
            assert!(decode_event(&unknown.to_string()).is_err());
        }
        assert!(
            decode_event(
                r#"{"kind":"FutureProviderFact","payload":{"attempt_id":"codec-v4-attempt"}}"#,
            )
            .is_err()
        );
        let golden = encode_event(&ReducerEvent::ProviderDiagnosticRecorded {
            attempt_id,
            diagnostic: ProviderDiagnostic::new(
                "response.optional.telemetry",
                ProviderDiagnosticDisposition::IgnoredOptional,
            )
            .unwrap(),
        })
        .unwrap();
        assert_eq!(
            golden,
            r#"{"kind":"ProviderDiagnosticRecorded","payload":{"attempt_id":"codec-v4-attempt","diagnostic":{"event_type":"response.optional.telemetry","disposition":"IgnoredOptional"}}}"#
        );
    }

    #[test]
    fn assistant_text_capacity_rejection_codec_round_trips_private_facts() {
        let attempt_id = id("text-capacity-codec-attempt", ModelAttemptId::new);
        let turn_id = id("text-capacity-codec-turn", TurnId::new);
        let replay_event = ReducerEvent::ProviderResponseRejectionRecorded {
            attempt_id: attempt_id.clone(),
            rejection: ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 262_699,
                limit_bytes: 262_144,
            },
        };
        let encoded = encode_event(&replay_event).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            value["payload"]["rejection"],
            serde_json::json!({
                "ReplayCapacityExceeded": {
                    "actual_bytes": 262_699,
                    "limit_bytes": 262_144,
                }
            })
        );
        assert_eq!(decode_event(&encoded).unwrap(), replay_event);

        let rejection = ResponseRejection::AssistantTextCapacityExceeded {
            actual_bytes: 65_537,
            limit_bytes: 65_536,
        };
        let stored = serde_json::json!({
            "AssistantTextCapacityExceeded": {
                "actual_bytes": 65_537,
                "limit_bytes": 65_536,
            }
        });
        let event = ReducerEvent::ProviderResponseRejectionRecorded {
            attempt_id: attempt_id.clone(),
            rejection,
        };
        let encoded = encode_event(&event).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["payload"]["rejection"], stored);
        assert_eq!(decode_event(&encoded).unwrap(), event);

        let entry = SemanticLedgerEntry::ProviderResponseRejectionRecorded {
            turn_id,
            attempt_id: attempt_id.clone(),
            rejection,
        };
        let encoded = encode_ledger(&entry).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["payload"]["rejection"], stored);
        assert_eq!(decode_ledger(&encoded, &ProposalMap::new()).unwrap(), entry);

        let compaction = ReducerEvent::FailedContextCompactionRecorded {
            attempt_id,
            models: Some(request_models(None)),
            rejection: ContextCompactionRejection::ResponseRejected(rejection),
            usage: Vec::new(),
            elapsed_millis: Some(37),
        };
        let encoded = encode_event(&compaction).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["payload"]["rejection"]["ResponseRejected"], stored);
        assert_eq!(decode_event(&encoded).unwrap(), compaction);
    }

    #[test]
    fn response_rejections_round_trip_with_attempt_ownership_and_replay() {
        assert_response_rejections_round_trip_with_attempt_ownership_and_replay(
            ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 262_699,
                limit_bytes: 262_144,
            },
            ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 350_000,
                limit_bytes: 262_144,
            },
        );
    }

    #[test]
    fn assistant_text_capacity_rejections_round_trip_with_attempt_ownership_and_replay() {
        assert_response_rejections_round_trip_with_attempt_ownership_and_replay(
            ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes: 65_537,
                limit_bytes: 65_536,
            },
            ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes: 70_000,
                limit_bytes: 65_536,
            },
        );
    }

    fn assert_response_rejections_round_trip_with_attempt_ownership_and_replay(
        response_rejection: ResponseRejection,
        compaction_rejection: ResponseRejection,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("response-rejection.db");
        let session_id = id("rejection-session", SessionId::new);
        let turn_id = id("rejection-turn", TurnId::new);
        let attempt_id = id("rejection-attempt", ModelAttemptId::new);
        let compaction_id = id("rejection-compaction", ModelAttemptId::new);
        let usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(20),
            Some(30_000),
            Some(3),
            None,
            Some(30_020),
        )
        .unwrap()
        .with_cache_creation_input_tokens(Some(7))
        .unwrap();
        let compaction_usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(60),
            Some(15),
            Some(10),
            None,
            Some(75),
        )
        .unwrap()
        .with_cache_creation_input_tokens(Some(20))
        .unwrap();
        let input = SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: "explain the change".to_owned(),
            attachments: Vec::new(),
        };
        let rejection_entry = SemanticLedgerEntry::ProviderResponseRejectionRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            rejection: response_rejection,
        };
        let terminal = ProviderTerminal::completed()
            .with_service_tier(ProviderServiceTier::new("future_Tier-9").unwrap())
            .with_speed(ProviderSpeed::new("fast").unwrap())
            .with_models(request_models(Some("reported-b")));
        let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
        let commit = |journal: &mut SqliteRuntimeJournal,
                      command: &str,
                      action: ReducerAction,
                      ledger: Vec<SemanticLedgerEntry>| {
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
        };
        commit(
            &mut journal,
            "rejection-start-turn",
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
            vec![input.clone()],
        );
        commit(
            &mut journal,
            "rejection-start-attempt",
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "rejection-settle-attempt",
            ReducerAction::RecordRejectedProviderBatch {
                attempt_id: attempt_id.clone(),
                usage: vec![usage.clone()],
                diagnostics: Vec::new(),
                terminal: terminal.clone(),
                rejection: response_rejection,
            },
            vec![rejection_entry.clone()],
        );
        commit(
            &mut journal,
            "rejection-settle-compaction",
            ReducerAction::RecordFailedContextCompaction {
                attempt_id: compaction_id.clone(),
                models: Some(request_models(Some("compaction-c"))),
                rejection: ContextCompactionRejection::ResponseRejected(compaction_rejection),
                usage: vec![compaction_usage.clone()],
                elapsed_millis: Some(37),
            },
            Vec::new(),
        );
        drop(journal);

        let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
        let replayed = reopened.replay().unwrap();
        assert_eq!(&replayed.projection, reopened.projection());
        assert_eq!(replayed.projection.context_epoch(), ContextEpoch(0));
        assert_eq!(replayed.projection.compacted_ledger_entries(), 0);
        let expected_ledger = vec![input, rejection_entry.clone()];
        assert_eq!(reopened.ledger(), expected_ledger);
        assert_eq!(replayed.ledger, expected_ledger);
        let turn = replayed.projection.current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 1);
        let attempt = &turn.attempts()[0];
        assert_eq!(attempt.id(), &attempt_id);
        assert_eq!(attempt.response_rejection(), Some(response_rejection));
        assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Completed));
        assert_eq!(attempt.terminal_detail(), Some(&terminal));
        assert_eq!(
            attempt.terminal_detail().unwrap().speed().unwrap().as_str(),
            "fast"
        );
        assert!(attempt.transport_ended());
        assert_eq!(attempt.usage(), std::slice::from_ref(&usage));
        assert!(attempt.assistant_items().is_empty());
        assert!(attempt.tool_calls().is_empty());

        assert_eq!(reopened.records().len(), 4);
        let settlement = &reopened.records()[2];
        assert_eq!(settlement.ledger(), std::slice::from_ref(&rejection_entry));
        let rejection_fact = settlement
            .events()
            .iter()
            .find(|record| {
                matches!(
                    record.event(),
                    ReducerEvent::ProviderResponseRejectionRecorded { .. }
                )
            })
            .unwrap();
        assert_eq!(
            rejection_fact.event(),
            &ReducerEvent::ProviderResponseRejectionRecorded {
                attempt_id,
                rejection: response_rejection,
            }
        );
        assert!(rejection_fact.durable_event_envelope().is_none());
        assert!(
            settlement
                .events()
                .iter()
                .any(|record| matches!(record.event(), ReducerEvent::TurnFailed { .. }))
        );
        let compaction_fact = reopened.records()[3].events()[0].event();
        assert_eq!(
            compaction_fact,
            &ReducerEvent::FailedContextCompactionRecorded {
                attempt_id: compaction_id,
                models: Some(request_models(Some("compaction-c"))),
                rejection: ContextCompactionRejection::ResponseRejected(compaction_rejection),
                usage: vec![compaction_usage],
                elapsed_millis: Some(37),
            }
        );
    }

    #[test]
    fn current_summary_codec_round_trips_diagnostic_metadata_with_metrics() {
        let usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(20),
            Some(5),
            Some(3),
            None,
            Some(25),
        )
        .unwrap()
        .with_cache_creation_input_tokens(Some(7))
        .unwrap();
        let diagnostic = ProviderDiagnostic::new(
            "anthropic.input_transformations.model_binding_mismatch",
            ProviderDiagnosticDisposition::Informational,
        )
        .unwrap();
        let attempt_id = id("summary-request", ModelAttemptId::new);
        let models = request_models(Some("summary-reported-b"));
        let summary = ContextSummary::new(ContextEpoch(2), 7, "compressed context")
            .unwrap()
            .with_request_models(attempt_id.clone(), models.clone())
            .with_compaction_metrics(vec![usage.clone()], Some(41))
            .with_diagnostics(vec![diagnostic.clone()]);

        let event = ReducerEvent::ContextCompacted {
            summary: summary.clone(),
        };
        let encoded_event = encode_event(&event).unwrap();
        assert!(encoded_event.contains("\"diagnostics\":[{"));
        assert_eq!(decode_event(&encoded_event).unwrap(), event);

        let entry = SemanticLedgerEntry::ContextSummaryCommitted { summary };
        let encoded_entry = encode_ledger(&entry).unwrap();
        assert!(encoded_entry.contains("\"disposition\":\"Informational\""));
        let SemanticLedgerEntry::ContextSummaryCommitted { summary } =
            decode_ledger(&encoded_entry, &ProposalMap::new()).unwrap()
        else {
            panic!("summary ledger entry should round-trip");
        };
        assert_eq!(summary.request_models(), Some((&attempt_id, &models)));
        assert_eq!(summary.diagnostics(), std::slice::from_ref(&diagnostic));
        assert_eq!(summary.usage(), std::slice::from_ref(&usage));
        assert_eq!(summary.elapsed_millis(), Some(41));
    }

    #[test]
    fn cache_creation_usage_round_trips_through_events_and_summary_ledger() {
        let attempt_id = id("cache-creation-codec-attempt", ModelAttemptId::new);
        for creation in [None, Some(0), Some(7)] {
            let usage = ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(20),
                Some(5),
                Some(3),
                None,
                Some(25),
            )
            .unwrap()
            .with_cache_creation_input_tokens(creation)
            .unwrap();
            let event = ReducerEvent::ProviderUsageRecorded {
                attempt_id: attempt_id.clone(),
                usage: usage.clone(),
            };
            let summary = ContextSummary::new(ContextEpoch(2), 7, "compressed context")
                .unwrap()
                .with_compaction_metrics(vec![usage.clone()], Some(41));
            let compacted = ReducerEvent::ContextCompacted {
                summary: summary.clone(),
            };
            let failed = ReducerEvent::FailedContextCompactionRecorded {
                attempt_id: attempt_id.clone(),
                models: None,
                rejection: ContextCompactionRejection::EmptySummary,
                usage: vec![usage],
                elapsed_millis: Some(41),
            };
            let entry = SemanticLedgerEntry::ContextSummaryCommitted { summary };
            let encoded_event = encode_event(&event).unwrap();
            let encoded_compacted = encode_event(&compacted).unwrap();
            let encoded_failed = encode_event(&failed).unwrap();
            let encoded_entry = encode_ledger(&entry).unwrap();
            let expected = creation.map(serde_json::Value::from);

            for (encoded, usage_is_array) in [
                (&encoded_event, false),
                (&encoded_compacted, true),
                (&encoded_failed, true),
                (&encoded_entry, true),
            ] {
                let value: serde_json::Value = serde_json::from_str(encoded).unwrap();
                let usage = if usage_is_array {
                    &value["payload"]["usage"][0]
                } else {
                    &value["payload"]["usage"]
                };
                assert_eq!(usage.get("cache_creation_input_tokens"), expected.as_ref());
            }
            assert_eq!(decode_event(&encoded_event).unwrap(), event);
            assert_eq!(decode_event(&encoded_compacted).unwrap(), compacted);
            assert_eq!(decode_event(&encoded_failed).unwrap(), failed);
            assert_eq!(
                decode_ledger(&encoded_entry, &ProposalMap::new()).unwrap(),
                entry
            );
        }
    }

    #[test]
    fn cache_creation_usage_rejects_invalid_persisted_values() {
        let usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(20),
            Some(5),
            Some(3),
            None,
            Some(25),
        )
        .unwrap()
        .with_cache_creation_input_tokens(Some(7))
        .unwrap();
        let event = ReducerEvent::ProviderUsageRecorded {
            attempt_id: id("cache-invalid-attempt", ModelAttemptId::new),
            usage: usage.clone(),
        };
        let summary = ContextSummary::new(ContextEpoch(2), 7, "compressed context")
            .unwrap()
            .with_compaction_metrics(vec![usage], Some(41));
        let compacted = ReducerEvent::ContextCompacted {
            summary: summary.clone(),
        };
        let entry = SemanticLedgerEntry::ContextSummaryCommitted { summary };
        for (encoded, usage_is_array, is_ledger) in [
            (encode_event(&event).unwrap(), false, false),
            (encode_event(&compacted).unwrap(), true, false),
            (encode_ledger(&entry).unwrap(), true, true),
        ] {
            let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            let decode_error = |payload: &serde_json::Value| {
                if is_ledger {
                    decode_ledger(&payload.to_string(), &ProposalMap::new()).unwrap_err()
                } else {
                    decode_event(&payload.to_string()).unwrap_err()
                }
            };
            for invalid in [
                serde_json::json!(-1),
                serde_json::json!("7"),
                serde_json::json!(18),
            ] {
                let mut payload = value.clone();
                let usage = if usage_is_array {
                    &mut payload["payload"]["usage"][0]
                } else {
                    &mut payload["payload"]["usage"]
                };
                usage["cache_creation_input_tokens"] = invalid.clone();
                let error = decode_error(&payload);
                if invalid == serde_json::json!(18) {
                    assert!(
                        error
                            .to_string()
                            .contains("provider_usage.cache_creation_input_tokens")
                    );
                }
            }

            let mut overflow = value.clone();
            let usage = if usage_is_array {
                &mut overflow["payload"]["usage"][0]
            } else {
                &mut overflow["payload"]["usage"]
            };
            usage["input_tokens"] = serde_json::Value::Null;
            usage["cached_input_tokens"] = serde_json::json!(u64::MAX);
            usage["cache_creation_input_tokens"] = serde_json::json!(1);
            assert!(
                decode_error(&overflow)
                    .to_string()
                    .contains("provider_usage.cache_creation_input_tokens")
            );

            let mut unknown = value;
            let usage = if usage_is_array {
                &mut unknown["payload"]["usage"][0]
            } else {
                &mut unknown["payload"]["usage"]
            };
            usage["unexpected_usage_field"] = serde_json::json!(true);
            decode_error(&unknown);
        }
    }

    #[test]
    fn current_codecs_reject_unknown_fields_and_kinds() {
        let event = ReducerEvent::TurnStarted {
            turn_id: id("codec-unknown-turn", TurnId::new),
        };
        let encoded = encode_event(&event).unwrap();
        let mut encoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        encoded["payload"]["unexpected"] = serde_json::json!(true);
        assert!(decode_event(&encoded.to_string()).is_err());
        encoded["kind"] = serde_json::json!("FutureRecoveryEvent");
        assert!(decode_event(&encoded.to_string()).is_err());

        let entry = SemanticLedgerEntry::UserInputAccepted {
            turn_id: id("codec-unknown-ledger-turn", TurnId::new),
            source: TurnInputSource::User,
            input: "unknown".to_owned(),
            attachments: Vec::new(),
        };
        let mut encoded: serde_json::Value =
            serde_json::from_str(&encode_ledger(&entry).unwrap()).unwrap();
        encoded["payload"]["unexpected"] = serde_json::json!(true);
        assert!(decode_ledger(&encoded.to_string(), &ProposalMap::new()).is_err());
        encoded["kind"] = serde_json::json!("FutureLedgerEntry");
        assert!(decode_ledger(&encoded.to_string(), &ProposalMap::new()).is_err());
    }

    #[test]
    fn mutation_codec_persists_permissions_and_rejects_missing_field() {
        let record = mutation_record(ManagedMutationOperation::Create)
            .with_proposed_permissions(0o751)
            .unwrap();
        let stored = StoredManagedMutationRecordV3::from(&record);
        let encoded = serde_json::to_string(&stored).unwrap();
        let decoded: StoredManagedMutationRecordV3 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            decoded.decode().unwrap().proposed_permissions(),
            Some(0o751)
        );

        let mut legacy: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("proposed_permissions");
        assert!(serde_json::from_value::<StoredManagedMutationRecordV3>(legacy).is_err());

        let move_record = mutation_record(ManagedMutationOperation::Move);
        let encoded =
            serde_json::to_string(&StoredManagedMutationRecordV3::from(&move_record)).unwrap();
        let mut missing_destination: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        missing_destination
            .as_object_mut()
            .unwrap()
            .remove("move_destination");
        assert!(
            serde_json::from_value::<StoredManagedMutationRecordV3>(missing_destination).is_err()
        );
        let decoded: StoredManagedMutationRecordV3 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.decode().unwrap(), move_record);
    }

    #[test]
    fn persisted_tool_intent_digest_must_match_its_canonical_fields() {
        let (_, attempt_id, tool_call_id, _, _, _proposal, intent) = fixtures();
        let event = ReducerEvent::ToolIntentRecorded {
            attempt_id,
            tool_call_id,
            intent,
        };
        let encoded = encode_event(&event).unwrap();
        let mut encoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        encoded["payload"]["intent"]["digest"] = serde_json::json!(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        );
        assert!(decode_event(&encoded.to_string()).is_err());

        let event = ReducerEvent::ToolEffectOutcomeRecorded {
            attempt_id: id("codec-result-attempt", ModelAttemptId::new),
            tool_call_id: id("codec-result-call", ToolCallId::new),
            intent_digest: IntentDigest::new("codec-result-digest").unwrap(),
            effect_id: id("codec-result-effect", EffectId::new),
            outcome: EffectOutcome::Applied,
            result: None,
        };
        let encoded = encode_event(&event).unwrap();
        let mut encoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        encoded["payload"].as_object_mut().unwrap().remove("result");
        assert!(decode_event(&encoded.to_string()).is_err());
    }
}
