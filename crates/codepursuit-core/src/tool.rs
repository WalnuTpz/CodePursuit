use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CanonicalToolOutcome, EffectDisposition, EffectId, EffectOutcome,
    ToolCallId, ToolResult, WorkspaceId,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::error::Error;
use std::fmt;

pub const MAX_TOOL_NAME_BYTES: usize = 256;
pub(crate) const MAX_TOOL_ARGUMENT_BYTES: usize = 64 * 1024;
const MAX_TOOL_PRINCIPAL_ID_BYTES: usize = 256;

pub const TASK_PLAN_OPERATION: &str = "task.plan";
pub const USER_ASK_OPERATION: &str = "user.ask";
pub const GOAL_REPORT_OPERATION: &str = "agent.goal.report";
// These principal IDs are durable authorization identities; keep them stable across product renames.
pub const BUILTIN_TOOL_PRINCIPAL_ID_V1: &str = "skein.builtin.coding-tools.v1";
pub const LOCAL_REWIND_PRINCIPAL_ID: &str = "skein.rewind";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProposal {
    tool_call_id: ToolCallId,
    name: String,
    finalized_arguments: String,
}

impl ToolProposal {
    pub fn new(
        tool_call_id: ToolCallId,
        name: impl Into<String>,
        finalized_arguments: impl Into<String>,
    ) -> Result<Self, InvalidToolProposal> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(InvalidToolProposal::EmptyName);
        }
        if name.len() > MAX_TOOL_NAME_BYTES {
            return Err(InvalidToolProposal::NameTooLarge);
        }
        let finalized_arguments = finalized_arguments.into();
        if finalized_arguments.trim().is_empty() {
            return Err(InvalidToolProposal::EmptyArguments);
        }
        if finalized_arguments.len() > MAX_TOOL_ARGUMENT_BYTES {
            return Err(InvalidToolProposal::ArgumentsTooLarge);
        }
        Ok(Self {
            tool_call_id,
            name,
            finalized_arguments,
        })
    }

    pub fn tool_call_id(&self) -> &ToolCallId {
        &self.tool_call_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn finalized_arguments(&self) -> &str {
        &self.finalized_arguments
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidToolProposal {
    EmptyName,
    EmptyArguments,
    NameTooLarge,
    ArgumentsTooLarge,
}

impl fmt::Display for InvalidToolProposal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => write!(formatter, "Tool proposal name must not be empty"),
            Self::EmptyArguments => {
                write!(
                    formatter,
                    "Tool proposal finalized arguments must not be empty"
                )
            }
            Self::NameTooLarge => write!(formatter, "Tool proposal name exceeds its bound"),
            Self::ArgumentsTooLarge => {
                write!(formatter, "Tool proposal arguments exceed their bound")
            }
        }
    }
}

impl Error for InvalidToolProposal {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IntentDigest(String);

impl IntentDigest {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidToolIntent> {
        let value = value.into();
        if value.trim().is_empty() {
            Err(InvalidToolIntent::EmptyIntentDigest)
        } else {
            Ok(Self(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidToolIntent> {
        let value = value.into();
        if value.trim().is_empty() {
            Err(InvalidToolIntent::EmptyIdempotencyKey)
        } else {
            Ok(Self(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectRecovery {
    SafeRetry,
    RetryWithIdempotencyKey(IdempotencyKey),
    ReconcileBeforeRetry,
    ManualRecovery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedEffect {
    effect_id: EffectId,
    recovery: EffectRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolPrincipalKind {
    Builtin,
    Skill,
    Hook,
    Mcp,
    Lsp,
    RuntimeSubagent,
}

impl ToolPrincipalKind {
    fn canonical_label(self) -> &'static [u8] {
        match self {
            Self::Builtin => b"builtin",
            Self::Skill => b"skill",
            Self::Hook => b"hook",
            Self::Mcp => b"mcp",
            Self::Lsp => b"lsp",
            Self::RuntimeSubagent => b"runtime-subagent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolPrincipal {
    kind: ToolPrincipalKind,
    id: String,
    workspace_id: WorkspaceId,
}

impl ToolPrincipal {
    pub fn new(
        kind: ToolPrincipalKind,
        id: impl Into<String>,
        workspace_id: WorkspaceId,
    ) -> Result<Self, InvalidToolPrincipal> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(InvalidToolPrincipal::EmptyId);
        }
        if id.len() > MAX_TOOL_PRINCIPAL_ID_BYTES {
            return Err(InvalidToolPrincipal::IdTooLarge);
        }
        Ok(Self {
            kind,
            id,
            workspace_id,
        })
    }

    pub fn kind(&self) -> ToolPrincipalKind {
        self.kind
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidToolPrincipal {
    EmptyId,
    IdTooLarge,
}

impl fmt::Display for InvalidToolPrincipal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyId => write!(formatter, "Tool principal ID must not be empty"),
            Self::IdTooLarge => write!(formatter, "Tool principal ID exceeds its bound"),
        }
    }
}

impl Error for InvalidToolPrincipal {}

impl PlannedEffect {
    pub fn new(effect_id: EffectId, recovery: EffectRecovery) -> Self {
        Self {
            effect_id,
            recovery,
        }
    }

    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    pub fn recovery(&self) -> &EffectRecovery {
        &self.recovery
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolIntent {
    tool_call_id: ToolCallId,
    digest: IntentDigest,
    principal: ToolPrincipal,
    normalized_operation: String,
    normalized_arguments: String,
    resources: Vec<String>,
    egress_destinations: Vec<String>,
    effects: Vec<PlannedEffect>,
}

impl ToolIntent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tool_call_id: ToolCallId,
        principal: ToolPrincipal,
        normalized_operation: impl Into<String>,
        normalized_arguments: impl Into<String>,
        resources: Vec<String>,
        egress_destinations: Vec<String>,
        effects: Vec<PlannedEffect>,
    ) -> Result<Self, InvalidToolIntent> {
        let normalized_operation = normalized_operation.into();
        if normalized_operation.trim().is_empty() {
            return Err(InvalidToolIntent::EmptyOperation);
        }
        if normalized_operation.len() > MAX_TOOL_NAME_BYTES {
            return Err(InvalidToolIntent::OperationTooLarge);
        }
        let normalized_arguments = normalized_arguments.into();
        if normalized_arguments.trim().is_empty() {
            return Err(InvalidToolIntent::EmptyArguments);
        }
        if normalized_arguments.len() > MAX_TOOL_ARGUMENT_BYTES {
            return Err(InvalidToolIntent::ArgumentsTooLarge);
        }
        if resources.iter().any(|resource| resource.trim().is_empty()) {
            return Err(InvalidToolIntent::EmptyResource);
        }
        if egress_destinations
            .iter()
            .any(|destination| destination.trim().is_empty())
        {
            return Err(InvalidToolIntent::EmptyEgressDestination);
        }
        if effects.is_empty() {
            return Err(InvalidToolIntent::NoEffects);
        }
        let mut effect_ids = HashSet::with_capacity(effects.len());
        if effects
            .iter()
            .any(|effect| !effect_ids.insert(effect.effect_id().clone()))
        {
            return Err(InvalidToolIntent::DuplicateEffectId);
        }
        let digest = canonical_digest_v1(
            &tool_call_id,
            &principal,
            &normalized_operation,
            &normalized_arguments,
            &resources,
            &egress_destinations,
            &effects,
        );
        Ok(Self {
            tool_call_id,
            digest,
            principal,
            normalized_operation,
            normalized_arguments,
            resources,
            egress_destinations,
            effects,
        })
    }

    pub fn tool_call_id(&self) -> &ToolCallId {
        &self.tool_call_id
    }

    pub fn digest(&self) -> &IntentDigest {
        &self.digest
    }

    pub fn principal(&self) -> &ToolPrincipal {
        &self.principal
    }

    pub fn normalized_operation(&self) -> &str {
        &self.normalized_operation
    }

    pub fn normalized_arguments(&self) -> &str {
        &self.normalized_arguments
    }

    pub fn resources(&self) -> &[String] {
        &self.resources
    }

    pub fn egress_destinations(&self) -> &[String] {
        &self.egress_destinations
    }

    pub fn effect(&self) -> &PlannedEffect {
        self.effects
            .first()
            .expect("ToolIntent construction guarantees at least one effect")
    }

    pub fn effects(&self) -> &[PlannedEffect] {
        &self.effects
    }

    pub fn has_canonical_digest_v1(&self) -> bool {
        self.digest == self.canonical_digest_v1()
    }

    fn canonical_digest_v1(&self) -> IntentDigest {
        canonical_digest_v1(
            &self.tool_call_id,
            &self.principal,
            &self.normalized_operation,
            &self.normalized_arguments,
            &self.resources,
            &self.egress_destinations,
            &self.effects,
        )
    }
}

pub fn is_builtin_user_interaction_intent(intent: &ToolIntent) -> bool {
    intent.normalized_operation() == USER_ASK_OPERATION && is_approval_free_builtin_intent(intent)
}

pub(crate) fn is_approval_free_builtin_intent(intent: &ToolIntent) -> bool {
    matches!(
        intent.normalized_operation(),
        TASK_PLAN_OPERATION | USER_ASK_OPERATION | GOAL_REPORT_OPERATION
    ) && intent.principal().kind() == ToolPrincipalKind::Builtin
        && intent.principal().id() == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && intent.resources().is_empty()
        && intent.egress_destinations().is_empty()
        && matches!(intent.effects(), [effect] if effect.recovery() == &EffectRecovery::SafeRetry)
}

#[allow(clippy::too_many_arguments)]
fn canonical_digest_v1(
    tool_call_id: &ToolCallId,
    principal: &ToolPrincipal,
    normalized_operation: &str,
    normalized_arguments: &str,
    resources: &[String],
    egress_destinations: &[String],
    effects: &[PlannedEffect],
) -> IntentDigest {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, b"skein-tool-intent-digest-v1");
    hash_field(&mut hasher, tool_call_id.as_str().as_bytes());
    hash_field(&mut hasher, principal.kind.canonical_label());
    hash_field(&mut hasher, principal.id.as_bytes());
    hash_field(&mut hasher, principal.workspace_id.as_str().as_bytes());
    hash_field(&mut hasher, normalized_operation.as_bytes());
    hash_field(&mut hasher, normalized_arguments.as_bytes());
    hash_list(&mut hasher, resources);
    hash_list(&mut hasher, egress_destinations);
    hasher.update((effects.len() as u64).to_be_bytes());
    for effect in effects {
        hash_field(&mut hasher, effect.effect_id.as_str().as_bytes());
        match &effect.recovery {
            EffectRecovery::SafeRetry => hash_field(&mut hasher, b"safe-retry"),
            EffectRecovery::RetryWithIdempotencyKey(key) => {
                hash_field(&mut hasher, b"retry-with-idempotency-key");
                hash_field(&mut hasher, key.as_str().as_bytes());
            }
            EffectRecovery::ReconcileBeforeRetry => {
                hash_field(&mut hasher, b"reconcile-before-retry");
            }
            EffectRecovery::ManualRecovery => hash_field(&mut hasher, b"manual-recovery"),
        }
    }
    let digest = hasher.finalize();
    let mut text = String::with_capacity(71);
    text.push_str("sha256:");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    IntentDigest(text)
}

fn hash_list(hasher: &mut Sha256, values: &[String]) {
    hasher.update((values.len() as u64).to_be_bytes());
    for value in values {
        hash_field(hasher, value.as_bytes());
    }
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidToolIntent {
    EmptyIntentDigest,
    EmptyOperation,
    EmptyArguments,
    OperationTooLarge,
    ArgumentsTooLarge,
    EmptyResource,
    EmptyEgressDestination,
    EmptyIdempotencyKey,
    NoEffects,
    DuplicateEffectId,
}

impl fmt::Display for InvalidToolIntent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyIntentDigest => write!(formatter, "ToolIntent digest must not be empty"),
            Self::EmptyOperation => write!(formatter, "ToolIntent operation must not be empty"),
            Self::EmptyArguments => {
                write!(
                    formatter,
                    "ToolIntent normalized arguments must not be empty"
                )
            }
            Self::OperationTooLarge => write!(formatter, "ToolIntent operation exceeds its bound"),
            Self::ArgumentsTooLarge => {
                write!(formatter, "ToolIntent arguments exceed their bound")
            }
            Self::EmptyResource => write!(formatter, "ToolIntent resources must not be empty"),
            Self::EmptyEgressDestination => {
                write!(
                    formatter,
                    "ToolIntent egress destinations must not be empty"
                )
            }
            Self::EmptyIdempotencyKey => write!(formatter, "idempotency key must not be empty"),
            Self::NoEffects => write!(formatter, "ToolIntent must declare at least one effect"),
            Self::DuplicateEffectId => write!(formatter, "ToolIntent effect IDs must be unique"),
        }
    }
}

impl Error for InvalidToolIntent {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationDecision {
    Allowed,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalState {
    pub(crate) approval_id: ApprovalId,
    pub(crate) intent_digest: IntentDigest,
    pub(crate) decision: Option<ApprovalDecision>,
    pub(crate) rejection_note: Option<String>,
}

impl ApprovalState {
    pub fn approval_id(&self) -> &ApprovalId {
        &self.approval_id
    }

    pub fn intent_digest(&self) -> &IntentDigest {
        &self.intent_digest
    }

    pub fn decision(&self) -> Option<ApprovalDecision> {
        self.decision
    }

    pub fn rejection_note(&self) -> Option<&str> {
        self.rejection_note.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolEffectPhase {
    Prepared,
    Started,
    OutcomeRecorded(EffectOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEffectState {
    pub(crate) effect_id: EffectId,
    pub(crate) intent_digest: IntentDigest,
    pub(crate) recovery: EffectRecovery,
    pub(crate) phase: ToolEffectPhase,
    pub(crate) result: Option<ToolResult>,
    pub(crate) outcome_recorded_during_interrupt: bool,
}

impl ToolEffectState {
    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    pub fn intent_digest(&self) -> &IntentDigest {
        &self.intent_digest
    }

    pub fn recovery(&self) -> &EffectRecovery {
        &self.recovery
    }

    pub fn phase(&self) -> ToolEffectPhase {
        self.phase
    }

    pub fn result(&self) -> Option<&ToolResult> {
        self.result.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallState {
    pub(crate) proposal: ToolProposal,
    pub(crate) intent: Option<ToolIntent>,
    pub(crate) authorization: Option<AuthorizationDecision>,
    pub(crate) approval: Option<ApprovalState>,
    pub(crate) effects: Vec<ToolEffectState>,
    pub(crate) committed_outcome: Option<CanonicalToolOutcome>,
}

impl ToolCallState {
    pub(crate) fn from_proposal(proposal: ToolProposal) -> Self {
        Self {
            proposal,
            intent: None,
            authorization: None,
            approval: None,
            effects: Vec::new(),
            committed_outcome: None,
        }
    }

    pub fn tool_call_id(&self) -> &ToolCallId {
        self.proposal.tool_call_id()
    }

    pub fn proposal(&self) -> &ToolProposal {
        &self.proposal
    }

    pub fn intent(&self) -> Option<&ToolIntent> {
        self.intent.as_ref()
    }

    pub fn authorization(&self) -> Option<AuthorizationDecision> {
        self.authorization
    }

    pub fn approval(&self) -> Option<&ApprovalState> {
        self.approval.as_ref()
    }

    pub fn effect(&self) -> Option<&ToolEffectState> {
        self.effects.last()
    }

    pub fn effects(&self) -> &[ToolEffectState] {
        &self.effects
    }

    pub fn committed_outcome(&self) -> Option<&CanonicalToolOutcome> {
        self.committed_outcome.as_ref()
    }

    pub(crate) fn has_unknown_effect_outcome(&self) -> bool {
        self.effects.iter().any(|effect| {
            effect.phase == ToolEffectPhase::OutcomeRecorded(EffectOutcome::OutcomeUnknown)
        }) || matches!(
            self.committed_outcome,
            Some(CanonicalToolOutcome::Effect(ref effect))
                if effect.outcome == EffectOutcome::OutcomeUnknown
        ) || matches!(
            self.committed_outcome,
            Some(CanonicalToolOutcome::Effects(ref effects))
                if effects.effects().iter().any(|effect| matches!(
                    effect,
                    EffectDisposition::Observed(observed)
                        if observed.outcome == EffectOutcome::OutcomeUnknown
                ))
        )
    }
}
