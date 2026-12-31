use crate::managed_preview::{ManagedPreview, ManagedPreviewStatus};
use crate::product::InvocationDisclosure;
use crate::session::SessionRuntime;
use crate::view::{
    DispatchNotStartedView, ModelAttemptOutcomeView, ProductView, ProductViewContent,
    ProviderObservationItemView, ProviderTerminalCauseView, ToolView, model_attempt_outcome_view,
    terminal_cause_view,
};
use codepursuit_core::{
    BoundedProviderText, ExecutionTransaction, InputAttachmentLineRange, InputAttachmentPath,
    InputAttachmentSelection, IntentDigest, ResponseRejection, SessionState, Sha256Digest,
    ToolEffectPhase, TurnLifecycle, TurnTerminalState, is_builtin_user_interaction_intent,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CommandId, ContextEpoch, DurableEventEnvelope,
    EffectOutcome, EventSequence, ModelAttemptId, Revision, SessionId, ToolCallId, ToolResult,
    TurnFailureReason, TurnId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::error::Error;
use std::fmt;

mod task_history;
#[cfg(test)]
mod task_history_tests;

pub(crate) use task_history::snapshot_jsonl_for_view;
pub use task_history::{ActiveBackgroundTask, BackgroundTaskHistory};

pub const INTERFACE_PROTOCOL_V1: &str = "skein.interface.v1";
pub const MAX_INTERFACE_JSONL_BYTES: usize = 128 * 1024;
pub const MAX_DURABLE_BATCH_EVENTS: usize = 64;
const MAX_DURABLE_BATCH_BYTES: usize = 1024 * 1024;
const MAX_ITEM_READ_BYTES: usize = 16 * 1024;

const COMMAND_OBSERVE: &str = "command.observe";
const COMMAND_START_TURN: &str = "command.start_turn";
const COMMAND_STEER_TURN: &str = "command.steer_turn";
const COMMAND_INTERRUPT: &str = "command.interrupt";
const COMMAND_APPROVAL: &str = "command.approval";
const COMMAND_USER_RESPONSE: &str = "command.user_response";
pub(crate) const COMMAND_PREVIEW_APPROVAL: &str = "command.preview_approval";
pub(crate) const COMMAND_READ_ITEM: &str = "command.read_item";
const COMMAND_ACK: &str = "command.ack";
const DURABLE_EVENT: &str = "event.durable";
const DURABLE_EVENT_REFERENCE: &str = "event.durable_reference";
const INVOCATION_DISCLOSURE: &str = "invocation.disclosure";
const SNAPSHOT: &str = "snapshot";
const PROBLEM: &str = "problem";
const APPROVAL_PREVIEW: &str = "approval.preview";
const ITEM_READ: &str = "item.read";

pub(crate) const RECOVERY_REMEDIATION: &str = "run `codepursuit inspect --config <config.json> <session>` or `codepursuit export --config <config.json> <session>`; if an earlier checkpoint exists, first run `codepursuit rewind --config <config.json> <session>` as a dry-run. Review the plan and use its ID with `--apply --confirm-scope <preview-id>` to create or continue a child Session. Managed rewind does not undo unmanaged process writes, external effects, or OutcomeUnknown; leaving the Session unchanged avoids another CodePursuit mutation";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterfaceEnvelope {
    pub protocol: String,
    pub kind: String,
    pub required: bool,
    pub session_id: SessionId,
    pub turn_id: Option<TurnId>,
    pub sequence: Option<EventSequence>,
    /// Last public event before this event or Headless snapshot, or zero at the start.
    /// Older v1 frames and snapshots built without a journal omit this field.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub previous_event_sequence: Option<EventSequence>,
    pub cursor: EventSequence,
    pub payload: Value,
}

#[derive(Clone, PartialEq, Eq)]
pub enum RuntimeCommand {
    Observe {
        command_id: CommandId,
    },
    StartTurn {
        command_id: CommandId,
        expected_revision: Revision,
        turn_id: TurnId,
        input: String,
        attachments: Vec<InputAttachmentSelection>,
    },
    SteerTurn {
        command_id: CommandId,
        expected_revision: Revision,
        turn_id: TurnId,
        input: String,
    },
    Interrupt {
        command_id: CommandId,
        expected_revision: Revision,
    },
    Approval {
        command_id: CommandId,
        expected_revision: Revision,
        approval_id: ApprovalId,
        intent_digest: IntentDigest,
        decision: ApprovalDecision,
        rejection_note: Option<String>,
    },
    UserResponse {
        command_id: CommandId,
        expected_revision: Revision,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        answer: String,
    },
}

/// Read-only Headless queries. These are deliberately separate from
/// [`RuntimeCommand`], whose variants all enter the owner command dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceQuery {
    PreviewApproval {
        command_id: CommandId,
        expected_revision: Revision,
        approval_id: ApprovalId,
        intent_digest: IntentDigest,
    },
    ReadItem {
        command_id: CommandId,
        item: ItemSelector,
        offset: u64,
        limit: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ItemSelector {
    Assistant {
        assistant_item_id: AssistantItemId,
    },
    Tool {
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
    },
    ProviderObservation {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
    },
    Event {
        sequence: EventSequence,
    },
    BackgroundTasks {
        snapshot_id: String,
        start: u64,
    },
}

impl RuntimeCommand {
    fn command_id(&self) -> &CommandId {
        match self {
            Self::Observe { command_id }
            | Self::StartTurn { command_id, .. }
            | Self::SteerTurn { command_id, .. }
            | Self::Interrupt { command_id, .. }
            | Self::Approval { command_id, .. }
            | Self::UserResponse { command_id, .. } => command_id,
        }
    }

    fn expected_revision(&self) -> Option<Revision> {
        match self {
            Self::Observe { .. } => None,
            Self::StartTurn {
                expected_revision, ..
            }
            | Self::SteerTurn {
                expected_revision, ..
            }
            | Self::Interrupt {
                expected_revision, ..
            }
            | Self::Approval {
                expected_revision, ..
            }
            | Self::UserResponse {
                expected_revision, ..
            } => Some(*expected_revision),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandAcknowledgement {
    pub command_id: CommandId,
    pub accepted_revision: Revision,
}

pub struct ServedCommand {
    pub command: RuntimeCommand,
    pub cursor: EventSequence,
    pub acknowledgement_jsonl: String,
}

pub struct ExternalApprovalBinding {
    response_token: String,
    intent_digest: IntentDigest,
    expires_at_unix_milliseconds: i64,
}

impl ExternalApprovalBinding {
    pub fn new(
        response_token: impl Into<String>,
        intent_digest: IntentDigest,
        expires_at_unix_milliseconds: i64,
    ) -> Result<Self, InterfaceError> {
        let response_token = response_token.into();
        if response_token.is_empty() {
            return Err(InterfaceError::InvalidEnvelope(
                "external approval token is empty",
            ));
        }
        Ok(Self {
            response_token,
            intent_digest,
            expires_at_unix_milliseconds,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotTurnState {
    Active,
    Interrupting,
    Committing,
    Committed,
    Interrupted,
    Failed,
    RecoveryRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RuntimeSnapshotWire")]
pub struct RuntimeSnapshot {
    pub revision: Revision,
    pub context_epoch: ContextEpoch,
    pub turn: Option<TurnSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn_failure_reason: Option<TurnFailureReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_attempt_observation: Option<CurrentAttemptObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_observation: Option<CurrentProviderObservation>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub current_provider_observation_omitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_retry: Option<CurrentProviderRetry>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub background_tasks: Vec<BackgroundTaskSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_task_history: Option<BackgroundTaskHistory>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeSnapshotWire {
    revision: Revision,
    context_epoch: ContextEpoch,
    turn: Option<TurnSnapshot>,
    #[serde(default)]
    current_turn_failure_reason: Option<TurnFailureReason>,
    #[serde(default)]
    current_attempt_observation: Option<CurrentAttemptObservation>,
    #[serde(default)]
    current_provider_observation: Option<CurrentProviderObservation>,
    #[serde(default, deserialize_with = "deserialize_present")]
    current_provider_observation_omitted: Option<bool>,
    #[serde(default)]
    current_provider_retry: Option<CurrentProviderRetry>,
    #[serde(default)]
    background_tasks: Vec<BackgroundTaskSnapshot>,
    #[serde(default)]
    background_task_history: Option<BackgroundTaskHistory>,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<RuntimeSnapshotWire> for RuntimeSnapshot {
    type Error = &'static str;

    fn try_from(wire: RuntimeSnapshotWire) -> Result<Self, Self::Error> {
        if wire.current_provider_observation.is_some()
            && wire.current_provider_observation_omitted.is_some()
        {
            return Err(
                "provider observation metadata and its omission marker are mutually exclusive",
            );
        }
        if let Some(history) = &wire.background_task_history
            && (!wire.background_tasks.is_empty()
                || !matches!(history.item, ItemSelector::BackgroundTasks { start: 0, .. })
                || history.total == 0
                || history.active.len() > history.total)
        {
            return Err("invalid background task history");
        }
        Ok(Self {
            revision: wire.revision,
            context_epoch: wire.context_epoch,
            turn: wire.turn,
            current_turn_failure_reason: wire.current_turn_failure_reason,
            current_attempt_observation: wire.current_attempt_observation,
            current_provider_observation: wire.current_provider_observation,
            current_provider_observation_omitted: wire
                .current_provider_observation_omitted
                .unwrap_or(false),
            current_provider_retry: wire.current_provider_retry,
            background_tasks: wire.background_tasks,
            background_task_history: wire.background_task_history,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurrentProviderObservation {
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub items: Vec<ProviderObservationItemView>,
    pub omitted_items: usize,
    pub omitted_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CurrentProviderRetryWire")]
pub struct CurrentProviderRetry {
    pub attempt_id: ModelAttemptId,
    pub retry_at_unix_ms: u64,
    pub terminal_cause: ProviderTerminalCauseView,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentProviderRetryWire {
    attempt_id: ModelAttemptId,
    retry_at_unix_ms: u64,
    terminal_cause: ProviderTerminalCauseView,
}

impl TryFrom<CurrentProviderRetryWire> for CurrentProviderRetry {
    type Error = &'static str;

    fn try_from(wire: CurrentProviderRetryWire) -> Result<Self, Self::Error> {
        if wire.retry_at_unix_ms > 9_007_199_254_740_991 {
            return Err("Provider retry timestamp exceeds the exact JSON integer range");
        }
        let ProviderTerminalCauseView::Failure { code, message, .. } = &wire.terminal_cause else {
            return Err("a scheduled Provider retry requires the original failure");
        };
        BoundedProviderText::new(code.as_str())
            .map_err(|_| "invalid Provider retry failure code")?;
        BoundedProviderText::new(message.as_str())
            .map_err(|_| "invalid Provider retry failure message")?;
        Ok(Self {
            attempt_id: wire.attempt_id,
            retry_at_unix_ms: wire.retry_at_unix_ms,
            terminal_cause: wire.terminal_cause,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CurrentAttemptObservationWire")]
pub struct CurrentAttemptObservation {
    pub attempt_id: ModelAttemptId,
    pub outcome: Option<ModelAttemptOutcomeView>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::view::serialize_response_rejection"
    )]
    pub response_rejection: Option<ResponseRejection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_not_started: Option<DispatchNotStartedView>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentAttemptObservationWire {
    attempt_id: ModelAttemptId,
    outcome: Option<ModelAttemptOutcomeView>,
    #[serde(
        default,
        deserialize_with = "crate::view::response_rejection_serde::deserialize_optional"
    )]
    response_rejection: Option<ResponseRejection>,
    #[serde(default, deserialize_with = "deserialize_present")]
    dispatch_not_started: Option<DispatchNotStartedView>,
}

impl TryFrom<CurrentAttemptObservationWire> for CurrentAttemptObservation {
    type Error = &'static str;

    fn try_from(wire: CurrentAttemptObservationWire) -> Result<Self, Self::Error> {
        match (
            &wire.response_rejection,
            &wire.dispatch_not_started,
            wire.outcome,
        ) {
            (Some(_), None, _) | (None, Some(_), None) => Ok(Self {
                attempt_id: wire.attempt_id,
                outcome: wire.outcome,
                response_rejection: wire.response_rejection,
                dispatch_not_started: wire.dispatch_not_started,
            }),
            _ => Err(
                "current attempt observation must contain exactly one local fact; a request not sent has no remote outcome",
            ),
        }
    }
}

impl CurrentAttemptObservation {
    pub fn response_rejection_details(&self) -> Option<(String, &'static str)> {
        self.response_rejection.map(|rejection| {
            (
                crate::view::response_rejection_summary(rejection),
                crate::view::response_rejection_guidance(rejection),
            )
        })
    }

    pub fn dispatch_not_started_details(&self) -> Option<(String, &'static str)> {
        self.dispatch_not_started
            .as_ref()
            .map(|fact| fact.details())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundTaskSnapshot {
    pub task_id: String,
    pub state: String,
    pub ready: bool,
    pub kind: String,
    pub program: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSnapshot {
    pub turn_id: TurnId,
    pub state: SnapshotTurnState,
    pub pending_approvals: Vec<ApprovalSnapshot>,
    pub pending_interaction: Option<UserInteractionSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalSnapshot {
    pub approval_id: ApprovalId,
    pub tool_call_id: ToolCallId,
    pub intent_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserInteractionSnapshot {
    pub tool_call_id: ToolCallId,
    pub intent_digest: String,
    pub question: String,
    pub choices: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableBatch {
    pub jsonl: String,
    pub cursor: EventSequence,
    pub has_more: bool,
}

pub fn encode_command_jsonl(
    session_id: SessionId,
    turn_id: Option<TurnId>,
    cursor: EventSequence,
    command: &RuntimeCommand,
) -> Result<String, InterfaceError> {
    encode_command_jsonl_inner(session_id, turn_id, cursor, command, None, false)
}

pub fn encode_external_approval_command_jsonl(
    session_id: SessionId,
    turn_id: TurnId,
    cursor: EventSequence,
    command: &RuntimeCommand,
    response_token: &str,
) -> Result<String, InterfaceError> {
    encode_command_jsonl_inner(
        session_id,
        Some(turn_id),
        cursor,
        command,
        Some(response_token),
        false,
    )
}

pub fn encode_local_approval_command_jsonl(
    session_id: SessionId,
    turn_id: TurnId,
    cursor: EventSequence,
    command: &RuntimeCommand,
) -> Result<String, InterfaceError> {
    encode_command_jsonl_inner(session_id, Some(turn_id), cursor, command, None, true)
}

pub fn encode_query_jsonl(
    session_id: SessionId,
    turn_id: impl Into<Option<TurnId>>,
    cursor: EventSequence,
    query: &InterfaceQuery,
) -> Result<String, InterfaceError> {
    let (kind, payload) = match query {
        InterfaceQuery::PreviewApproval {
            command_id,
            expected_revision,
            approval_id,
            intent_digest,
        } => (
            COMMAND_PREVIEW_APPROVAL,
            serde_json::to_value(PreviewApprovalPayload {
                command_id: command_id.clone(),
                expected_revision: *expected_revision,
                approval_id: approval_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
            }),
        ),
        InterfaceQuery::ReadItem {
            command_id,
            item,
            offset,
            limit,
        } => (
            COMMAND_READ_ITEM,
            serde_json::to_value(ReadItemPayload {
                command_id: command_id.clone(),
                item: item.clone(),
                offset: *offset,
                limit: *limit,
            }),
        ),
    };
    let payload = payload.map_err(|error| InterfaceError::Json(error.to_string()))?;
    encode_envelope(&InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: kind.to_owned(),
        required: true,
        session_id,
        turn_id: turn_id.into(),
        sequence: None,
        previous_event_sequence: None,
        cursor,
        payload,
    })
}

fn encode_command_jsonl_inner(
    session_id: SessionId,
    turn_id: Option<TurnId>,
    cursor: EventSequence,
    command: &RuntimeCommand,
    response_token: Option<&str>,
    local_approval_authority: bool,
) -> Result<String, InterfaceError> {
    let (kind, payload) = command_payload(command, response_token, local_approval_authority)?;
    encode_envelope(&InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: kind.to_owned(),
        required: true,
        session_id,
        turn_id,
        sequence: None,
        previous_event_sequence: None,
        cursor,
        payload,
    })
}

pub fn invocation_disclosure_jsonl(
    session_id: SessionId,
    cursor: EventSequence,
    disclosure: &InvocationDisclosure,
) -> Result<String, InterfaceError> {
    encode_envelope(&InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: INVOCATION_DISCLOSURE.to_owned(),
        required: true,
        session_id,
        turn_id: None,
        sequence: None,
        previous_event_sequence: None,
        cursor,
        payload: serde_json::to_value(disclosure)
            .map_err(|error| InterfaceError::Json(error.to_string()))?,
    })
}

pub fn snapshot_jsonl(
    projection: &SessionState,
    cursor: EventSequence,
) -> Result<String, InterfaceError> {
    snapshot_jsonl_with_background_tasks(projection, cursor, Vec::new())
}

pub fn snapshot_jsonl_with_background_tasks(
    projection: &SessionState,
    cursor: EventSequence,
    background_tasks: Vec<BackgroundTaskSnapshot>,
) -> Result<String, InterfaceError> {
    task_history::snapshot_with_tasks(
        projection.session_id(),
        cursor,
        None,
        &mut runtime_snapshot(projection),
        background_tasks.into_iter(),
    )
}

fn encode_snapshot(
    session_id: &SessionId,
    cursor: EventSequence,
    previous_event_sequence: Option<EventSequence>,
    snapshot: &mut RuntimeSnapshot,
) -> Result<String, InterfaceError> {
    let payload = serde_json::to_value(&*snapshot)
        .map_err(|error| InterfaceError::Json(error.to_string()))?;
    let mut envelope = InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: SNAPSHOT.to_owned(),
        required: true,
        session_id: session_id.clone(),
        turn_id: snapshot.turn.as_ref().map(|turn| turn.turn_id.clone()),
        sequence: None,
        previous_event_sequence,
        cursor,
        payload,
    };
    match encode_envelope(&envelope) {
        Err(InterfaceError::MessageTooLarge) if snapshot.current_provider_observation.is_some() => {
            snapshot.current_provider_observation = None;
            snapshot.current_provider_observation_omitted = true;
            envelope.payload = serde_json::to_value(snapshot)
                .map_err(|error| InterfaceError::Json(error.to_string()))?;
            encode_envelope(&envelope)
        }
        result => result,
    }
}

pub fn problem_jsonl(
    session_id: SessionId,
    turn_id: Option<TurnId>,
    cursor: EventSequence,
    problem: &InterfaceProblem,
) -> Result<String, InterfaceError> {
    encode_envelope(&InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: PROBLEM.to_owned(),
        required: true,
        session_id,
        turn_id,
        sequence: None,
        previous_event_sequence: None,
        cursor,
        payload: serde_json::to_value(problem)
            .map_err(|error| InterfaceError::Json(error.to_string()))?,
    })
}

pub fn serve_one_command(
    line: &str,
    projection: &SessionState,
    durable_cursor: EventSequence,
    approval_binding: Option<&ExternalApprovalBinding>,
    now_unix_milliseconds: i64,
) -> Result<Option<ServedCommand>, InterfaceError> {
    serve_command_envelope(
        parse_envelope(line)?,
        projection,
        durable_cursor,
        approval_binding,
        false,
        now_unix_milliseconds,
    )
}

pub fn serve_one_command_with_local_approvals(
    line: &str,
    projection: &SessionState,
    durable_cursor: EventSequence,
    now_unix_milliseconds: i64,
) -> Result<Option<ServedCommand>, InterfaceError> {
    serve_command_envelope(
        parse_envelope(line)?,
        projection,
        durable_cursor,
        None,
        true,
        now_unix_milliseconds,
    )
}

pub(crate) fn serve_command_envelope(
    envelope: InterfaceEnvelope,
    projection: &SessionState,
    durable_cursor: EventSequence,
    approval_binding: Option<&ExternalApprovalBinding>,
    local_approval_authority: bool,
    now_unix_milliseconds: i64,
) -> Result<Option<ServedCommand>, InterfaceError> {
    let Some(inbound) = decode_command(envelope)? else {
        return Ok(None);
    };
    if inbound.session_id != *projection.session_id() {
        return Err(InterfaceError::SessionMismatch);
    }
    if inbound.cursor > durable_cursor {
        return Err(InterfaceError::CursorAhead);
    }
    validate_turn(&inbound, projection)?;
    if let Some(expected) = inbound.command.expected_revision()
        && expected != projection.revision()
    {
        return Err(InterfaceError::RevisionConflict {
            current: projection.revision(),
        });
    }
    if inbound.command.expected_revision().is_some()
        && projection
            .current_turn()
            .is_some_and(|turn| turn.terminal() == Some(TurnTerminalState::RecoveryRequired))
    {
        return Err(InterfaceError::RecoveryRequired);
    }
    if let RuntimeCommand::Approval {
        approval_id,
        intent_digest,
        decision,
        rejection_note,
        ..
    } = &inbound.command
    {
        if *decision == ApprovalDecision::StandingGrant {
            return Err(InterfaceError::UnsupportedApprovalDecision);
        }
        validate_approval_rejection_note(*decision, rejection_note.as_deref())
            .map_err(InterfaceError::InvalidEnvelope)?;
        validate_approval_response(
            projection,
            approval_id,
            intent_digest,
            *decision,
            rejection_note.as_deref(),
        )?;
        if local_approval_authority {
            if inbound.approval_response_token.is_some() {
                return Err(InterfaceError::ApprovalAuthorityMismatch);
            }
        } else {
            let binding = approval_binding.ok_or(InterfaceError::ApprovalBindingMissing)?;
            if now_unix_milliseconds >= binding.expires_at_unix_milliseconds {
                return Err(InterfaceError::ApprovalExpired);
            }
            if inbound.approval_response_token.as_deref() != Some(binding.response_token.as_str())
                || intent_digest != &binding.intent_digest
            {
                return Err(InterfaceError::ApprovalBindingMismatch);
            }
        }
    }
    if let RuntimeCommand::UserResponse {
        tool_call_id,
        intent_digest,
        answer,
        ..
    } = &inbound.command
    {
        let result = crate::tools::user_answer_result(answer)
            .map_err(|_| InterfaceError::InvalidEnvelope("user response answer is invalid"))?;
        validate_user_response(projection, tool_call_id, intent_digest, &result)?;
    }
    let acknowledgement = CommandAcknowledgement {
        command_id: inbound.command.command_id().clone(),
        accepted_revision: projection.revision(),
    };
    let acknowledgement_jsonl = encode_envelope(&InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: COMMAND_ACK.to_owned(),
        required: true,
        session_id: inbound.session_id,
        turn_id: inbound.turn_id,
        sequence: None,
        previous_event_sequence: None,
        cursor: durable_cursor,
        payload: serde_json::to_value(acknowledgement)
            .map_err(|error| InterfaceError::Json(error.to_string()))?,
    })?;
    Ok(Some(ServedCommand {
        command: inbound.command,
        cursor: inbound.cursor,
        acknowledgement_jsonl,
    }))
}

pub(crate) fn serve_query_envelope(
    envelope: InterfaceEnvelope,
    projection: &SessionState,
    durable_cursor: EventSequence,
    product_view: &ProductView,
    runtime: &SessionRuntime,
) -> Result<String, InterfaceError> {
    validate_query_envelope(&envelope, projection, durable_cursor)?;
    match envelope.kind.as_str() {
        COMMAND_PREVIEW_APPROVAL => {
            validate_query_turn(envelope.turn_id.as_ref(), projection)?;
            let payload = decode_payload::<PreviewApprovalPayload>(envelope.payload)?;
            let intent_digest = IntentDigest::new(payload.intent_digest)
                .map_err(|_| InterfaceError::InvalidEnvelope("preview intent digest is empty"))?;
            if payload.expected_revision != projection.revision() {
                return Err(InterfaceError::RevisionConflict {
                    current: projection.revision(),
                });
            }
            let turn = projection
                .current_turn()
                .expect("query envelope validation requires a current Turn");
            if turn.lifecycle() != TurnLifecycle::Active {
                return Err(InterfaceError::ApprovalNotPending);
            }
            let pending_binding = turn
                .attempts()
                .iter()
                .rev()
                .find_map(|attempt| {
                    attempt.tool_calls().iter().find_map(|tool| {
                        tool.approval()
                            .filter(|approval| {
                                approval.approval_id() == &payload.approval_id
                                    && approval.intent_digest() == &intent_digest
                                    && approval.decision().is_none()
                            })
                            .map(|_| (attempt.id().clone(), tool.tool_call_id().clone()))
                    })
                })
                .ok_or(InterfaceError::ApprovalNotPending)?;
            let tool = product_view
                .tool_view(turn.id(), &pending_binding.0, &pending_binding.1)
                .filter(|tool| {
                    tool.intent_digest == intent_digest.as_str()
                        && tool.approval.as_ref().is_some_and(|approval| {
                            approval.approval_id == payload.approval_id
                                && approval.decision.is_none()
                        })
                })
                .ok_or(InterfaceError::ApprovalNotPending)?;
            let managed_preview = runtime
                .pending_managed_preview(&payload.approval_id, &intent_digest)
                .map_err(|_| InterfaceError::ManagedPreviewFailed)?;
            encode_approval_preview_reply(
                PreviewReplyContext {
                    session_id: envelope.session_id,
                    turn_id: envelope.turn_id,
                    cursor: envelope.cursor,
                },
                ApprovalPreviewPayloadOut {
                    command_id: payload.command_id,
                    revision: projection.revision(),
                    approval_id: payload.approval_id,
                    intent_digest: intent_digest.as_str().to_owned(),
                    tool,
                    managed_preview,
                },
            )
        }
        COMMAND_READ_ITEM => {
            let payload = decode_payload::<ReadItemPayload>(envelope.payload);
            let mut previous_answer = None;
            // Preserve current-Turn validation before malformed payload errors.
            match payload.as_ref().map(|payload| &payload.item) {
                Ok(ItemSelector::Assistant { assistant_item_id }) => {
                    let (Some(turn), Some(current)) =
                        (envelope.turn_id.as_ref(), projection.current_turn())
                    else {
                        return Err(InterfaceError::TurnMismatch);
                    };
                    if turn != current.id() {
                        // Another Turn may have started before the editor reconnected.
                        previous_answer = product_view.assistant_content(turn, assistant_item_id);
                        if previous_answer.is_none() {
                            return Err(InterfaceError::TurnMismatch);
                        }
                    }
                }
                Ok(ItemSelector::Event { .. } | ItemSelector::ProviderObservation { .. }) => {
                    if envelope.turn_id.is_none() {
                        return Err(InterfaceError::TurnMismatch);
                    }
                }
                Ok(ItemSelector::BackgroundTasks { .. }) => {
                    if projection.current_turn().map(|turn| turn.id()) != envelope.turn_id.as_ref()
                    {
                        return Err(InterfaceError::TurnMismatch);
                    }
                }
                _ => validate_query_turn(envelope.turn_id.as_ref(), projection)?,
            }
            let payload = payload?;
            if !(1..=MAX_ITEM_READ_BYTES as u64).contains(&payload.limit) {
                return Err(InterfaceError::InvalidItemReadLimit);
            }
            let serialized = match &payload.item {
                ItemSelector::BackgroundTasks { snapshot_id, start } => serde_json::to_string(
                    &task_history::read_group(product_view, snapshot_id, *start)?,
                ),
                ItemSelector::Event { sequence } => {
                    let turn_id = envelope
                        .turn_id
                        .as_ref()
                        .expect("event query validation requires a Turn ID");
                    let event = find_durable_event(runtime.records(), turn_id, *sequence)?;
                    serde_json::to_string(&event)
                }
                ItemSelector::ProviderObservation {
                    attempt_id,
                    assistant_item_id,
                } => {
                    let record = runtime
                        .provider_output_record(attempt_id, assistant_item_id)
                        .map_err(|error| InterfaceError::ItemUnavailable(error.to_string()))?;
                    if envelope.turn_id.as_ref() != Some(&record.turn_id) {
                        return Err(InterfaceError::TurnMismatch);
                    }
                    serde_json::to_string(&ProviderObservationRecord::from(record))
                }
                _ => {
                    let content = if let Some(answer) = previous_answer {
                        answer
                    } else {
                        let turn_id = envelope.turn_id.as_ref().expect("validated item Turn ID");
                        find_committed_item(product_view, turn_id, &payload.item)?
                    };
                    serde_json::to_string(content)
                }
            }
            .map_err(|error| InterfaceError::Json(error.to_string()))?;
            let start = usize::try_from(payload.offset)
                .map_err(|_| InterfaceError::InvalidItemReadOffset)?;
            if start > serialized.len() || !serialized.is_char_boundary(start) {
                return Err(InterfaceError::InvalidItemReadOffset);
            }
            let end = utf8_page_end(&serialized, start, payload.limit)?;
            let content = serialized[start..end].to_owned();
            let response = ItemReadPayloadOut {
                command_id: payload.command_id,
                item: payload.item,
                offset: payload.offset,
                content,
                next_offset: u64::try_from(end).expect("serialized JSON fits in address space"),
                done: end == serialized.len(),
            };
            encode_query_reply(
                ITEM_READ,
                envelope.session_id,
                envelope.turn_id,
                envelope.cursor,
                response,
            )
        }
        _ => unreachable!("only Headless query kinds reach the query dispatcher"),
    }
}

fn utf8_page_end(serialized: &str, start: usize, limit: u64) -> Result<usize, InterfaceError> {
    let requested_end = start
        .saturating_add(usize::try_from(limit).expect("item read limit is bounded"))
        .min(serialized.len());
    let mut end = requested_end;
    while !serialized.is_char_boundary(end) {
        end -= 1;
    }
    if end == start && start < serialized.len() {
        return Err(InterfaceError::InvalidItemReadLimit);
    }
    Ok(end)
}

fn validate_query_envelope(
    envelope: &InterfaceEnvelope,
    projection: &SessionState,
    durable_cursor: EventSequence,
) -> Result<(), InterfaceError> {
    if envelope.protocol != INTERFACE_PROTOCOL_V1 {
        return Err(InterfaceError::UnsupportedProtocol);
    }
    if !envelope.required {
        return Err(InterfaceError::InvalidEnvelope(
            "queries must be marked required",
        ));
    }
    if envelope.sequence.is_some() {
        return Err(InterfaceError::InvalidEnvelope(
            "queries cannot carry a durable sequence",
        ));
    }
    if envelope.session_id != *projection.session_id() {
        return Err(InterfaceError::SessionMismatch);
    }
    if envelope.cursor > durable_cursor {
        return Err(InterfaceError::CursorAhead);
    }
    if envelope.cursor < durable_cursor {
        return Err(InterfaceError::CursorStale {
            current: durable_cursor,
        });
    }
    Ok(())
}

fn validate_query_turn(
    turn_id: Option<&TurnId>,
    projection: &SessionState,
) -> Result<(), InterfaceError> {
    if projection
        .current_turn()
        .is_none_or(|turn| Some(turn.id()) != turn_id)
    {
        return Err(InterfaceError::TurnMismatch);
    }
    Ok(())
}

fn find_durable_event(
    records: &[ExecutionTransaction],
    turn_id: &TurnId,
    sequence: EventSequence,
) -> Result<DurableEventEnvelope, InterfaceError> {
    let transaction_index = records.partition_point(|transaction| {
        transaction
            .events()
            .last()
            .is_some_and(|event| event.sequence() < sequence)
    });
    let transaction = records
        .get(transaction_index)
        .ok_or(InterfaceError::ItemNotFound)?;
    let event_index = transaction
        .events()
        .partition_point(|event| event.sequence() < sequence);
    let event = transaction
        .events()
        .get(event_index)
        .filter(|event| event.sequence() == sequence)
        .and_then(|event| event.durable_event_envelope())
        .ok_or(InterfaceError::ItemNotFound)?;
    if &event.turn_id != turn_id {
        return Err(InterfaceError::TurnMismatch);
    }
    Ok(event)
}

fn find_committed_item<'a>(
    product_view: &'a ProductView,
    turn_id: &TurnId,
    selector: &ItemSelector,
) -> Result<&'a ProductViewContent, InterfaceError> {
    match selector {
        ItemSelector::Assistant { assistant_item_id } => product_view
            .assistant_content(turn_id, assistant_item_id)
            .ok_or(InterfaceError::ItemNotFound),
        ItemSelector::Tool {
            attempt_id,
            tool_call_id,
        } => product_view
            .tool_content(turn_id, attempt_id, tool_call_id)
            .filter(|content| {
                matches!(content, ProductViewContent::Tool(tool) if tool.outcome.is_some())
            })
            .ok_or(InterfaceError::ItemNotFound),
        ItemSelector::Event { .. }
        | ItemSelector::ProviderObservation { .. }
        | ItemSelector::BackgroundTasks { .. } => {
            unreachable!("only assistant and tool selectors use committed Turn items")
        }
    }
}

fn encode_approval_preview_reply(
    context: PreviewReplyContext,
    mut response: ApprovalPreviewPayloadOut<'_>,
) -> Result<String, InterfaceError> {
    match encode_query_reply(
        APPROVAL_PREVIEW,
        context.session_id.clone(),
        context.turn_id.clone(),
        context.cursor,
        response.clone(),
    ) {
        Err(InterfaceError::QueryReplyTooLarge) if response.managed_preview.is_some() => {
            let preview = response
                .managed_preview
                .as_mut()
                .expect("guarded by managed preview presence");
            preview.status = ManagedPreviewStatus::Unavailable;
            preview.before_text = None;
            preview.after_text = None;
            preview.reason = Some("too_large".to_owned());
            encode_query_reply(
                APPROVAL_PREVIEW,
                context.session_id,
                context.turn_id,
                context.cursor,
                response,
            )
        }
        result => result,
    }
}

fn encode_query_reply(
    kind: &str,
    session_id: SessionId,
    turn_id: Option<TurnId>,
    cursor: EventSequence,
    payload: impl Serialize,
) -> Result<String, InterfaceError> {
    encode_envelope(&InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: kind.to_owned(),
        required: true,
        session_id,
        turn_id,
        sequence: None,
        previous_event_sequence: None,
        cursor,
        payload: serde_json::to_value(payload)
            .map_err(|error| InterfaceError::Json(error.to_string()))?,
    })
    .map_err(|error| match error {
        InterfaceError::MessageTooLarge => InterfaceError::QueryReplyTooLarge,
        error => error,
    })
}

pub fn durable_batch(
    records: &[ExecutionTransaction],
    cursor: EventSequence,
    maximum_events: usize,
) -> Result<DurableBatch, InterfaceError> {
    durable_batch_and_last_event(records, cursor, maximum_events).map(|(batch, _)| batch)
}

pub(crate) fn durable_batch_and_last_event(
    records: &[ExecutionTransaction],
    cursor: EventSequence,
    maximum_events: usize,
) -> Result<(DurableBatch, EventSequence), InterfaceError> {
    if !(1..=MAX_DURABLE_BATCH_EVENTS).contains(&maximum_events) {
        return Err(InterfaceError::InvalidBatchLimit);
    }
    let first_transaction = records.partition_point(|transaction| {
        transaction
            .events()
            .last()
            .is_some_and(|event| event.sequence() <= cursor)
    });
    // A reconnect can point inside a transaction or at an internal record.
    // Search back once from that boundary, then advance only for emitted lines.
    let mut previous = records
        .iter()
        .take(first_transaction + 1)
        .rev()
        .flat_map(|transaction| transaction.events().iter().rev())
        .find(|event| event.sequence() <= cursor && event.event().durable_event().is_some())
        .map_or(EventSequence(0), |event| event.sequence());
    let mut jsonl = String::new();
    let mut emitted = 0;
    let mut has_more = false;
    'transactions: for transaction in &records[first_transaction..] {
        for event in transaction.events() {
            if event.sequence() <= cursor {
                continue;
            }
            let Some(durable) = event.durable_event_envelope() else {
                continue;
            };
            if emitted == maximum_events {
                has_more = true;
                break 'transactions;
            }
            let envelope = InterfaceEnvelope {
                protocol: INTERFACE_PROTOCOL_V1.to_owned(),
                kind: DURABLE_EVENT.to_owned(),
                required: true,
                session_id: durable.session_id.clone(),
                turn_id: Some(durable.turn_id.clone()),
                sequence: Some(durable.sequence),
                previous_event_sequence: Some(previous),
                cursor: durable.sequence,
                payload: serde_json::to_value(durable)
                    .map_err(|error| InterfaceError::Json(error.to_string()))?,
            };
            let line = match encode_envelope(&envelope) {
                Ok(line) => line,
                Err(InterfaceError::MessageTooLarge) => {
                    let event_kind = envelope.payload["event"]["kind"]
                        .as_str()
                        .expect("durable events serialize with a string kind");
                    let payload = serde_json::to_value(DurableEventReferencePayload {
                        event_kind,
                        item: ItemSelector::Event {
                            sequence: event.sequence(),
                        },
                    })
                    .map_err(|error| InterfaceError::Json(error.to_string()))?;
                    encode_envelope(&InterfaceEnvelope {
                        kind: DURABLE_EVENT_REFERENCE.to_owned(),
                        payload,
                        ..envelope
                    })?
                }
                Err(error) => return Err(error),
            };
            if !jsonl.is_empty() && jsonl.len() + line.len() > MAX_DURABLE_BATCH_BYTES {
                has_more = true;
                break 'transactions;
            }
            jsonl.push_str(&line);
            previous = event.sequence();
            emitted += 1;
        }
    }
    let batch = DurableBatch {
        jsonl,
        cursor: if emitted == 0 { cursor } else { previous },
        has_more,
    };
    Ok((batch, previous))
}

pub fn runtime_snapshot(projection: &SessionState) -> RuntimeSnapshot {
    runtime_snapshot_with_background_tasks(projection, Vec::new())
}

pub fn runtime_snapshot_with_background_tasks(
    projection: &SessionState,
    background_tasks: Vec<BackgroundTaskSnapshot>,
) -> RuntimeSnapshot {
    RuntimeSnapshot {
        revision: projection.revision(),
        context_epoch: projection.context_epoch(),
        background_tasks,
        background_task_history: None,
        current_turn_failure_reason: projection
            .current_turn()
            .and_then(|turn| turn.failure_reason()),
        current_attempt_observation: projection.current_attempt().and_then(|attempt| {
            let outcome = attempt.outcome().map(model_attempt_outcome_view);
            let response_rejection = attempt.response_rejection();
            let dispatch_not_started =
                attempt
                    .dispatch_not_started()
                    .map(|fact| DispatchNotStartedView {
                        reason: fact.reason().to_owned(),
                        truncated: fact.truncated(),
                    });
            match (&response_rejection, &dispatch_not_started, outcome) {
                (None, None, _) => None,
                (Some(_), None, _) | (None, Some(_), None) => Some(CurrentAttemptObservation {
                    attempt_id: attempt.id().clone(),
                    outcome,
                    response_rejection,
                    dispatch_not_started,
                }),
                _ => unreachable!(
                    "a local not-sent fact has no response rejection or remote outcome"
                ),
            }
        }),
        current_provider_observation: projection.current_turn().and_then(|turn| {
            let attempt = projection.current_attempt()?;
            let observation = attempt.provider_output_observation()?;
            Some(CurrentProviderObservation {
                turn_id: turn.id().clone(),
                attempt_id: attempt.id().clone(),
                items: observation
                    .items()
                    .iter()
                    .map(|item| ProviderObservationItemView {
                        assistant_item_id: item.assistant_item_id().clone(),
                        observed_bytes: item.observed_bytes(),
                        retained_bytes: item.retained_bytes(),
                        truncated: item.truncated(),
                    })
                    .collect(),
                omitted_items: observation.omitted_items(),
                omitted_bytes: observation.omitted_bytes(),
            })
        }),
        current_provider_observation_omitted: false,
        current_provider_retry: projection
            .current_turn()
            .filter(|turn| turn.lifecycle() == TurnLifecycle::Active)
            .and_then(|_| projection.current_attempt())
            .and_then(|attempt| {
                let retry_at_unix_ms = attempt.retry_at_unix_ms()?;
                let cause = attempt
                    .terminal_detail()
                    .and_then(|terminal| terminal.cause())
                    .expect("a scheduled Provider retry has a recorded failure");
                Some(CurrentProviderRetry {
                    attempt_id: attempt.id().clone(),
                    retry_at_unix_ms,
                    terminal_cause: terminal_cause_view(cause),
                })
            }),
        turn: projection.current_turn().map(|turn| {
            let current_attempt = if turn.lifecycle() == TurnLifecycle::Active {
                projection.current_attempt()
            } else {
                None
            };
            TurnSnapshot {
                turn_id: turn.id().clone(),
                state: snapshot_turn_state(turn.lifecycle()),
                pending_approvals: current_attempt
                    .into_iter()
                    .flat_map(|attempt| attempt.tool_calls())
                    .filter_map(|tool| {
                        let approval = tool.approval()?;
                        approval.decision().is_none().then(|| ApprovalSnapshot {
                            approval_id: approval.approval_id().clone(),
                            tool_call_id: tool.tool_call_id().clone(),
                            intent_digest: approval.intent_digest().as_str().to_owned(),
                        })
                    })
                    .collect(),
                pending_interaction: current_attempt.and_then(|attempt| {
                    attempt.tool_calls().iter().find_map(|tool| {
                        let intent = tool.intent()?;
                        if !is_builtin_user_interaction_intent(intent)
                            || tool.committed_outcome().is_some()
                            || tool.effects().last().is_none_or(|effect| {
                                !matches!(
                                    effect.phase(),
                                    ToolEffectPhase::Prepared
                                        | ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
                                )
                            })
                        {
                            return None;
                        }
                        let question = crate::tools::pending_user_question(intent)
                            .expect("a pending builtin user interaction has canonical arguments");
                        Some(UserInteractionSnapshot {
                            tool_call_id: tool.tool_call_id().clone(),
                            intent_digest: intent.digest().as_str().to_owned(),
                            question: question.question().to_owned(),
                            choices: question.choices().map(<[String]>::to_vec),
                        })
                    })
                }),
            }
        }),
    }
}

fn snapshot_turn_state(lifecycle: TurnLifecycle) -> SnapshotTurnState {
    match lifecycle {
        TurnLifecycle::Active => SnapshotTurnState::Active,
        TurnLifecycle::Interrupting => SnapshotTurnState::Interrupting,
        TurnLifecycle::Committing => SnapshotTurnState::Committing,
        TurnLifecycle::Terminal(TurnTerminalState::Committed) => SnapshotTurnState::Committed,
        TurnLifecycle::Terminal(TurnTerminalState::Interrupted) => SnapshotTurnState::Interrupted,
        TurnLifecycle::Terminal(TurnTerminalState::Failed) => SnapshotTurnState::Failed,
        TurnLifecycle::Terminal(TurnTerminalState::RecoveryRequired) => {
            SnapshotTurnState::RecoveryRequired
        }
    }
}

struct InboundCommand {
    session_id: SessionId,
    turn_id: Option<TurnId>,
    cursor: EventSequence,
    command: RuntimeCommand,
    approval_response_token: Option<String>,
}

pub(crate) fn parse_envelope(line: &str) -> Result<InterfaceEnvelope, InterfaceError> {
    if line.len() > MAX_INTERFACE_JSONL_BYTES {
        return Err(InterfaceError::MessageTooLarge);
    }
    let envelope: InterfaceEnvelope =
        serde_json::from_str(line).map_err(|error| InterfaceError::Json(error.to_string()))?;
    if envelope.previous_event_sequence.is_some() {
        return Err(InterfaceError::InvalidEnvelope(
            "previous_event_sequence is only valid on output",
        ));
    }
    Ok(envelope)
}

fn decode_command(envelope: InterfaceEnvelope) -> Result<Option<InboundCommand>, InterfaceError> {
    if envelope.protocol != INTERFACE_PROTOCOL_V1 {
        return Err(InterfaceError::UnsupportedProtocol);
    }
    if envelope.sequence.is_some() {
        return Err(InterfaceError::InvalidEnvelope(
            "commands cannot carry a durable sequence",
        ));
    }
    let mut approval_response_token = None;
    let command = match envelope.kind.as_str() {
        COMMAND_OBSERVE => decode_payload::<ObservePayload>(envelope.payload).map(|payload| {
            RuntimeCommand::Observe {
                command_id: payload.command_id,
            }
        })?,
        COMMAND_START_TURN => {
            decode_payload::<StartTurnPayload>(envelope.payload).and_then(|payload| {
                let attachments = payload
                    .attachments
                    .into_iter()
                    .map(StartTurnAttachmentV1::into_selection)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(RuntimeCommand::StartTurn {
                    command_id: payload.command_id,
                    expected_revision: payload.expected_revision,
                    turn_id: payload.turn_id,
                    input: payload.input,
                    attachments,
                })
            })?
        }
        COMMAND_STEER_TURN => {
            let payload = decode_payload::<SteerTurnPayload>(envelope.payload)?;
            let turn_id = envelope
                .turn_id
                .clone()
                .ok_or(InterfaceError::InvalidEnvelope(
                    "steer command requires the current Turn ID",
                ))?;
            if payload.input.trim().is_empty() {
                return Err(InterfaceError::InvalidEnvelope(
                    "steer command input is empty",
                ));
            }
            RuntimeCommand::SteerTurn {
                command_id: payload.command_id,
                expected_revision: payload.expected_revision,
                turn_id,
                input: payload.input,
            }
        }
        COMMAND_INTERRUPT => {
            decode_payload::<InterruptPayload>(envelope.payload).map(|payload| {
                RuntimeCommand::Interrupt {
                    command_id: payload.command_id,
                    expected_revision: payload.expected_revision,
                }
            })?
        }
        COMMAND_APPROVAL => {
            let payload = decode_payload::<ApprovalPayload>(envelope.payload)?;
            approval_response_token = payload.response_token;
            RuntimeCommand::Approval {
                command_id: payload.command_id,
                expected_revision: payload.expected_revision,
                approval_id: payload.approval_id,
                intent_digest: IntentDigest::new(payload.intent_digest).map_err(|_| {
                    InterfaceError::InvalidEnvelope("approval intent digest is empty")
                })?,
                decision: payload.decision,
                rejection_note: payload.rejection_note,
            }
        }
        COMMAND_USER_RESPONSE => {
            let payload = decode_payload::<UserResponsePayload>(envelope.payload)?;
            RuntimeCommand::UserResponse {
                command_id: payload.command_id,
                expected_revision: payload.expected_revision,
                tool_call_id: payload.tool_call_id,
                intent_digest: IntentDigest::new(payload.intent_digest).map_err(|_| {
                    InterfaceError::InvalidEnvelope("user response intent digest is empty")
                })?,
                answer: payload.answer,
            }
        }
        unknown if unknown.starts_with("command.") || envelope.required => {
            return Err(InterfaceError::UnknownRequiredKind(unknown.to_owned()));
        }
        _ => return Ok(None),
    };
    if !envelope.required {
        return Err(InterfaceError::InvalidEnvelope(
            "commands must be marked required",
        ));
    }
    Ok(Some(InboundCommand {
        session_id: envelope.session_id,
        turn_id: envelope.turn_id,
        cursor: envelope.cursor,
        command,
        approval_response_token,
    }))
}

fn validate_turn(
    inbound: &InboundCommand,
    projection: &SessionState,
) -> Result<(), InterfaceError> {
    match &inbound.command {
        RuntimeCommand::Observe { .. } => Ok(()),
        RuntimeCommand::StartTurn { turn_id, .. } => {
            if inbound.turn_id.as_ref() == Some(turn_id) {
                Ok(())
            } else {
                Err(InterfaceError::TurnMismatch)
            }
        }
        RuntimeCommand::SteerTurn { turn_id, .. } => {
            if inbound.turn_id.as_ref() == Some(turn_id)
                && projection
                    .current_turn()
                    .is_some_and(|turn| turn.id() == turn_id)
            {
                Ok(())
            } else {
                Err(InterfaceError::TurnMismatch)
            }
        }
        RuntimeCommand::Interrupt { .. }
        | RuntimeCommand::Approval { .. }
        | RuntimeCommand::UserResponse { .. } => {
            if inbound.turn_id.as_ref() == projection.current_turn().map(|turn| turn.id()) {
                Ok(())
            } else {
                Err(InterfaceError::TurnMismatch)
            }
        }
    }
}

fn validate_user_response(
    projection: &SessionState,
    tool_call_id: &ToolCallId,
    intent_digest: &IntentDigest,
    result: &ToolResult,
) -> Result<(), InterfaceError> {
    let pending = projection.current_turn().is_some_and(|turn| {
        turn.lifecycle() == TurnLifecycle::Active
            && turn
                .attempts()
                .iter()
                .flat_map(|attempt| attempt.tool_calls())
                .any(|tool| {
                    tool.tool_call_id() == tool_call_id
                        && tool.intent().is_some_and(|intent| {
                            is_builtin_user_interaction_intent(intent)
                                && intent.digest() == intent_digest
                        })
                        && tool.effects().last().is_some_and(|effect| {
                            effect.phase() == ToolEffectPhase::Prepared
                                || (effect.phase()
                                    == ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
                                    && effect.result() == Some(result))
                        })
                        && tool.committed_outcome().is_none()
                })
    });
    if pending {
        Ok(())
    } else {
        Err(InterfaceError::UserInteractionNotPending)
    }
}

fn validate_approval_response(
    projection: &SessionState,
    approval_id: &ApprovalId,
    intent_digest: &IntentDigest,
    decision: ApprovalDecision,
    rejection_note: Option<&str>,
) -> Result<(), InterfaceError> {
    let matches = projection.current_turn().is_some_and(|turn| {
        turn.lifecycle() == TurnLifecycle::Active
            && turn
                .attempts()
                .iter()
                .flat_map(|attempt| attempt.tool_calls())
                .filter_map(|tool| tool.approval())
                .any(|approval| {
                    approval.approval_id() == approval_id
                        && approval.intent_digest() == intent_digest
                        && approval.decision().is_none_or(|recorded| {
                            recorded == decision && approval.rejection_note() == rejection_note
                        })
                })
    });
    if matches {
        Ok(())
    } else {
        Err(InterfaceError::ApprovalNotPending)
    }
}

pub(crate) fn validate_approval_rejection_note(
    decision: ApprovalDecision,
    rejection_note: Option<&str>,
) -> Result<(), &'static str> {
    let Some(rejection_note) = rejection_note else {
        return Ok(());
    };
    if decision != ApprovalDecision::Deny {
        return Err("rejection_note is only valid with a deny decision");
    }
    if rejection_note.trim().is_empty() {
        return Err("rejection_note must not be blank");
    }
    if rejection_note.len() > codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES {
        return Err("rejection_note exceeds the 64 KiB context-fragment limit");
    }
    Ok(())
}

fn command_payload(
    command: &RuntimeCommand,
    response_token: Option<&str>,
    local_approval_authority: bool,
) -> Result<(&'static str, Value), InterfaceError> {
    let (kind, payload) = match command {
        RuntimeCommand::Observe { command_id } => (
            COMMAND_OBSERVE,
            serde_json::to_value(ObservePayload {
                command_id: command_id.clone(),
            }),
        ),
        RuntimeCommand::StartTurn {
            command_id,
            expected_revision,
            turn_id,
            input,
            attachments,
        } => (
            COMMAND_START_TURN,
            serde_json::to_value(StartTurnPayload {
                command_id: command_id.clone(),
                expected_revision: *expected_revision,
                turn_id: turn_id.clone(),
                input: input.clone(),
                attachments: attachments
                    .iter()
                    .map(StartTurnAttachmentV1::try_from)
                    .collect::<Result<_, _>>()?,
            }),
        ),
        RuntimeCommand::SteerTurn {
            command_id,
            expected_revision,
            input,
            ..
        } => (
            COMMAND_STEER_TURN,
            serde_json::to_value(SteerTurnPayload {
                command_id: command_id.clone(),
                expected_revision: *expected_revision,
                input: input.clone(),
            }),
        ),
        RuntimeCommand::Interrupt {
            command_id,
            expected_revision,
        } => (
            COMMAND_INTERRUPT,
            serde_json::to_value(InterruptPayload {
                command_id: command_id.clone(),
                expected_revision: *expected_revision,
            }),
        ),
        RuntimeCommand::Approval {
            command_id,
            expected_revision,
            approval_id,
            intent_digest,
            decision,
            rejection_note,
        } => {
            if response_token.is_none() && !local_approval_authority {
                return Err(InterfaceError::InvalidEnvelope(
                    "external approval encoding requires a response token",
                ));
            }
            (
                COMMAND_APPROVAL,
                serde_json::to_value(ApprovalPayload {
                    command_id: command_id.clone(),
                    expected_revision: *expected_revision,
                    approval_id: approval_id.clone(),
                    intent_digest: intent_digest.as_str().to_owned(),
                    decision: *decision,
                    rejection_note: rejection_note.clone(),
                    response_token: response_token.map(str::to_owned),
                }),
            )
        }
        RuntimeCommand::UserResponse {
            command_id,
            expected_revision,
            tool_call_id,
            intent_digest,
            answer,
        } => (
            COMMAND_USER_RESPONSE,
            serde_json::to_value(UserResponsePayload {
                command_id: command_id.clone(),
                expected_revision: *expected_revision,
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.as_str().to_owned(),
                answer: answer.clone(),
            }),
        ),
    };
    payload
        .map(|payload| (kind, payload))
        .map_err(|error| InterfaceError::Json(error.to_string()))
}

fn encode_envelope(envelope: &InterfaceEnvelope) -> Result<String, InterfaceError> {
    let mut line =
        serde_json::to_string(envelope).map_err(|error| InterfaceError::Json(error.to_string()))?;
    line.push('\n');
    if line.len() > MAX_INTERFACE_JSONL_BYTES {
        return Err(InterfaceError::MessageTooLarge);
    }
    Ok(line)
}

fn decode_payload<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, InterfaceError> {
    serde_json::from_value(payload).map_err(|error| InterfaceError::Json(error.to_string()))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservePayload {
    command_id: CommandId,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartTurnPayload {
    command_id: CommandId,
    expected_revision: Revision,
    turn_id: TurnId,
    input: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<StartTurnAttachmentV1>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum StartTurnAttachmentV1 {
    WholeFile(String),
    CheckedFile {
        path: String,
        expected_sha256: String,
    },
    Lines {
        path: String,
        line_start: u32,
        line_end: u32,
        expected_sha256: String,
    },
}

impl StartTurnAttachmentV1 {
    fn into_selection(self) -> Result<InputAttachmentSelection, InterfaceError> {
        let parse_path = |path: String| {
            reject_local_material_path(&path)?;
            InputAttachmentPath::new(path).map_err(|_| {
                InterfaceError::InvalidEnvelope(
                    "attachments require Workspace-relative paths without parent traversal or absolute local file paths",
                )
            })
        };
        let digest = |value: &str| {
            Sha256Digest::from_lower_hex(value).map_err(|_| {
                InterfaceError::InvalidEnvelope(
                    "expected_sha256 must be a SHA-256 digest in lowercase hexadecimal",
                )
            })
        };
        Ok(match self {
            Self::WholeFile(path) => InputAttachmentSelection::whole_file(parse_path(path)?),
            Self::CheckedFile {
                path,
                expected_sha256,
            } => InputAttachmentSelection::whole_file_with_digest(
                parse_path(path)?,
                digest(&expected_sha256)?,
            ),
            Self::Lines {
                path,
                line_start,
                line_end,
                expected_sha256,
            } => {
                let range = InputAttachmentLineRange::new(line_start, line_end).ok_or(
                    InterfaceError::InvalidEnvelope(
                        "attachment line ranges require a positive start and ordered inclusive endpoints",
                    ),
                )?;
                InputAttachmentSelection::lines(parse_path(path)?, range, digest(&expected_sha256)?)
            }
        })
    }
}

fn reject_local_material_path(path: &str) -> Result<(), InterfaceError> {
    if path.starts_with("material:") {
        return Err(InterfaceError::InvalidEnvelope(
            "local material selections are not supported by the Headless attachment protocol",
        ));
    }
    Ok(())
}

impl TryFrom<&InputAttachmentSelection> for StartTurnAttachmentV1 {
    type Error = InterfaceError;

    fn try_from(selection: &InputAttachmentSelection) -> Result<Self, Self::Error> {
        if selection.fixed_image_source().is_some() {
            return Err(InterfaceError::InvalidEnvelope(
                "fixed image selections are not supported by the Headless attachment protocol",
            ));
        }
        reject_local_material_path(selection.as_str())?;
        let path = selection.as_str().to_owned();
        let Some(digest) = selection.expected_digest() else {
            return Ok(Self::WholeFile(path));
        };
        let expected_sha256 = digest.to_lower_hex();
        Ok(match selection.line_range() {
            Some(range) => Self::Lines {
                path,
                line_start: range.start(),
                line_end: range.end(),
                expected_sha256,
            },
            None => Self::CheckedFile {
                path,
                expected_sha256,
            },
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SteerTurnPayload {
    command_id: CommandId,
    expected_revision: Revision,
    input: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterruptPayload {
    command_id: CommandId,
    expected_revision: Revision,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalPayload {
    command_id: CommandId,
    expected_revision: Revision,
    approval_id: ApprovalId,
    intent_digest: String,
    decision: ApprovalDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejection_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response_token: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewApprovalPayload {
    command_id: CommandId,
    expected_revision: Revision,
    approval_id: ApprovalId,
    intent_digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadItemPayload {
    command_id: CommandId,
    item: ItemSelector,
    offset: u64,
    limit: u64,
}

#[derive(Clone, Serialize)]
#[serde(deny_unknown_fields)]
struct ApprovalPreviewPayloadOut<'a> {
    command_id: CommandId,
    revision: Revision,
    approval_id: ApprovalId,
    intent_digest: String,
    tool: &'a ToolView,
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_preview: Option<ManagedPreview>,
}

struct PreviewReplyContext {
    session_id: SessionId,
    turn_id: Option<TurnId>,
    cursor: EventSequence,
}

#[derive(Serialize)]
struct DurableEventReferencePayload<'a> {
    event_kind: &'a str,
    item: ItemSelector,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct ItemReadPayloadOut {
    command_id: CommandId,
    item: ItemSelector,
    offset: u64,
    content: String,
    next_offset: u64,
    done: bool,
}

#[derive(Serialize)]
struct ProviderObservationRecord {
    source_session_id: SessionId,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    assistant_item_id: AssistantItemId,
    outcome: ModelAttemptOutcomeView,
    terminal_cause: Option<ProviderTerminalCauseView>,
    observed_bytes: u64,
    retained_bytes: u64,
    truncated: bool,
    text: String,
}

impl From<codepursuit_storage::ProviderOutputRecord> for ProviderObservationRecord {
    fn from(record: codepursuit_storage::ProviderOutputRecord) -> Self {
        Self {
            source_session_id: record.source_session_id,
            turn_id: record.turn_id,
            attempt_id: record.attempt_id,
            assistant_item_id: record.assistant_item_id,
            outcome: model_attempt_outcome_view(record.terminal.outcome()),
            terminal_cause: record.terminal.cause().map(terminal_cause_view),
            observed_bytes: record.observed_bytes,
            retained_bytes: record.retained_bytes,
            truncated: record.truncated,
            text: record.text,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserResponsePayload {
    command_id: CommandId,
    expected_revision: Revision,
    tool_call_id: ToolCallId,
    intent_digest: String,
    answer: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceCauseClass {
    MalformedInput,
    Conflict,
    Authorization,
    Recovery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterfaceProblem {
    pub code: String,
    pub message: String,
    pub cause_class: InterfaceCauseClass,
    pub remediation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceError {
    Json(String),
    MessageTooLarge,
    UnsupportedProtocol,
    UnknownRequiredKind(String),
    InvalidEnvelope(&'static str),
    SessionMismatch,
    TurnMismatch,
    CursorAhead,
    CursorStale { current: EventSequence },
    RevisionConflict { current: Revision },
    RecoveryRequired,
    ApprovalBindingMissing,
    ApprovalBindingMismatch,
    ApprovalAuthorityMismatch,
    ApprovalExpired,
    ApprovalNotPending,
    ManagedPreviewFailed,
    QueryReplyTooLarge,
    ItemNotFound,
    ItemUnavailable(String),
    InvalidItemReadLimit,
    InvalidItemReadOffset,
    UserInteractionNotPending,
    UnsupportedApprovalDecision,
    InvalidBatchLimit,
}

impl InterfaceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Json(_) => "interface.invalid_json",
            Self::MessageTooLarge => "interface.message_too_large",
            Self::UnsupportedProtocol => "interface.unsupported_protocol",
            Self::UnknownRequiredKind(_) => "interface.unknown_required_kind",
            Self::InvalidEnvelope(_) => "interface.invalid_envelope",
            Self::SessionMismatch => "interface.session_mismatch",
            Self::TurnMismatch => "interface.turn_mismatch",
            Self::CursorAhead => "interface.cursor_ahead",
            Self::CursorStale { .. } => "interface.cursor_stale",
            Self::RevisionConflict { .. } => "interface.revision_conflict",
            Self::RecoveryRequired => "interface.recovery_required",
            Self::ApprovalBindingMissing => "interface.approval_binding_missing",
            Self::ApprovalBindingMismatch => "interface.approval_binding_mismatch",
            Self::ApprovalAuthorityMismatch => "interface.approval_authority_mismatch",
            Self::ApprovalExpired => "interface.approval_expired",
            Self::ApprovalNotPending => "interface.approval_not_pending",
            Self::ManagedPreviewFailed => "interface.managed_preview_failed",
            Self::QueryReplyTooLarge => "interface.query_reply_too_large",
            Self::ItemNotFound => "interface.item_not_found",
            Self::ItemUnavailable(_) => "interface.item_unavailable",
            Self::InvalidItemReadLimit => "interface.invalid_item_read_limit",
            Self::InvalidItemReadOffset => "interface.invalid_item_read_offset",
            Self::UserInteractionNotPending => "interface.user_interaction_not_pending",
            Self::UnsupportedApprovalDecision => "interface.unsupported_approval_decision",
            Self::InvalidBatchLimit => "interface.invalid_batch_limit",
        }
    }

    pub fn problem(&self) -> InterfaceProblem {
        let (cause_class, remediation) = match self {
            Self::RevisionConflict { .. }
            | Self::CursorAhead
            | Self::CursorStale { .. }
            | Self::ItemNotFound
            | Self::ItemUnavailable(_)
            | Self::ManagedPreviewFailed
            | Self::UserInteractionNotPending => (
                InterfaceCauseClass::Conflict,
                "refresh the snapshot and retry with the current revision or cursor",
            ),
            Self::RecoveryRequired => (InterfaceCauseClass::Recovery, RECOVERY_REMEDIATION),
            Self::ApprovalBindingMissing
            | Self::ApprovalBindingMismatch
            | Self::ApprovalAuthorityMismatch
            | Self::ApprovalExpired
            | Self::ApprovalNotPending
            | Self::UnsupportedApprovalDecision => (
                InterfaceCauseClass::Authorization,
                "request a fresh approval response for the current intent",
            ),
            _ => (
                InterfaceCauseClass::MalformedInput,
                "send one current-v1 envelope with the documented fields",
            ),
        };
        InterfaceProblem {
            code: self.code().to_owned(),
            message: self.to_string(),
            cause_class,
            remediation: remediation.to_owned(),
        }
    }
}

impl fmt::Display for InterfaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(detail) => write!(formatter, "invalid interface JSON: {detail}"),
            Self::MessageTooLarge => write!(formatter, "interface JSONL message exceeds its bound"),
            Self::UnsupportedProtocol => write!(formatter, "unsupported interface protocol"),
            Self::UnknownRequiredKind(kind) => {
                write!(formatter, "unknown required interface message kind {kind}")
            }
            Self::InvalidEnvelope(detail) => {
                write!(formatter, "invalid interface envelope: {detail}")
            }
            Self::SessionMismatch => write!(formatter, "interface command targets another Session"),
            Self::TurnMismatch => write!(formatter, "interface command targets another Turn"),
            Self::CursorAhead => write!(formatter, "interface cursor is ahead of durable state"),
            Self::CursorStale { current } => write!(
                formatter,
                "interface query cursor is stale; current cursor is {}",
                current.0
            ),
            Self::RevisionConflict { current } => write!(
                formatter,
                "interface revision conflict; current revision is {}",
                current.0
            ),
            Self::RecoveryRequired => {
                write!(formatter, "Session requires recovery before mutation")
            }
            Self::ApprovalBindingMissing => {
                write!(formatter, "external approval binding is missing")
            }
            Self::ApprovalBindingMismatch => write!(
                formatter,
                "external approval binding does not match the intent"
            ),
            Self::ApprovalAuthorityMismatch => write!(
                formatter,
                "approval response does not match the authority selected for this Headless invocation"
            ),
            Self::ApprovalExpired => write!(formatter, "external approval response has expired"),
            Self::ApprovalNotPending => write!(formatter, "the bound approval is not pending"),
            Self::ManagedPreviewFailed => write!(
                formatter,
                "managed approval preview could not be produced for the current intent"
            ),
            Self::QueryReplyTooLarge => write!(
                formatter,
                "Headless query reply exceeds the 128 KiB JSONL bound"
            ),
            Self::ItemNotFound => write!(formatter, "the selected item is not present"),
            Self::ItemUnavailable(detail) => {
                write!(formatter, "the selected item is unavailable: {detail}")
            }
            Self::InvalidItemReadLimit => write!(
                formatter,
                "item read limit must be between 1 and 16384 bytes and fit one UTF-8 scalar at the requested offset"
            ),
            Self::InvalidItemReadOffset => write!(
                formatter,
                "item read offset must be a UTF-8 boundary within the selected item"
            ),
            Self::UserInteractionNotPending => {
                write!(formatter, "the bound user interaction is not pending")
            }
            Self::UnsupportedApprovalDecision => write!(
                formatter,
                "external standing grants require a scoped grant command"
            ),
            Self::InvalidBatchLimit => write!(formatter, "durable event batch limit is invalid"),
        }
    }
}

impl Error for InterfaceError {}

#[cfg(test)]
mod query_tests {
    use super::*;
    use crate::managed_preview::ManagedPreview;
    use crate::view::{ToolPrincipalKindView, ToolViewState};

    #[test]
    fn previous_event_sequence_is_optional_on_v1_output_and_forbidden_on_input() {
        let session = SessionId::new("wire").unwrap();
        let line = snapshot_jsonl(&SessionState::new(session.clone()), EventSequence(5)).unwrap();
        let mut legacy: Value = serde_json::from_str(&line).unwrap();
        assert!(legacy.get("previous_event_sequence").is_none());
        let decoded: InterfaceEnvelope = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(decoded.previous_event_sequence, None);
        for invalid in [
            Value::Null,
            Value::from(-1),
            Value::from(0.5),
            Value::from("0"),
        ] {
            legacy["previous_event_sequence"] = invalid;
            assert!(serde_json::from_value::<InterfaceEnvelope>(legacy.clone()).is_err());
        }
        let command = encode_command_jsonl(
            session,
            None,
            EventSequence(0),
            &RuntimeCommand::Observe {
                command_id: CommandId::new("observe").unwrap(),
            },
        )
        .unwrap();
        let mut input: Value = serde_json::from_str(&command).unwrap();
        assert!(input.get("previous_event_sequence").is_none());
        for invalid in [Value::from(0), Value::Null] {
            input["previous_event_sequence"] = invalid;
            assert!(parse_envelope(&input.to_string()).is_err());
        }
    }

    #[test]
    fn start_turn_v1_rejects_a_fixed_image_instead_of_encoding_its_path() {
        use codepursuit_core::{CasBlobReferenceV1, CasSensitivity, InputImageOrigin};

        let original = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([4; 32]),
            1200,
            "image/png",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let path = InputAttachmentPath::new("images/example.png").unwrap();
        let fixed = InputAttachmentSelection::fixed_image(
            path.clone(),
            original.clone(),
            InputImageOrigin {
                original_blob: original,
                original_width: 32,
                original_height: 16,
                transform: None,
                result_width: 32,
                result_height: 16,
            },
        )
        .unwrap();
        let session_id = SessionId::new("fixed-image-session").unwrap();
        let turn_id = TurnId::new("fixed-image-turn").unwrap();
        let command = |attachments| RuntimeCommand::StartTurn {
            command_id: CommandId::new("fixed-image-command").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn_id.clone(),
            input: "look".to_owned(),
            attachments,
        };
        assert!(matches!(
            encode_command_jsonl(
                session_id.clone(),
                Some(turn_id.clone()),
                EventSequence(0),
                &command(vec![fixed]),
            ),
            Err(InterfaceError::InvalidEnvelope(
                "fixed image selections are not supported by the Headless attachment protocol"
            ))
        ));

        let range = InputAttachmentLineRange::new(2, 3).unwrap();
        let digest = Sha256Digest::from_bytes([5; 32]);
        let jsonl = encode_command_jsonl(
            session_id,
            Some(turn_id.clone()),
            EventSequence(0),
            &command(vec![
                InputAttachmentSelection::whole_file(path),
                InputAttachmentSelection::lines(
                    InputAttachmentPath::new("note.txt").unwrap(),
                    range,
                    digest,
                ),
            ]),
        )
        .unwrap();
        let envelope: Value = serde_json::from_str(&jsonl).unwrap();
        assert_eq!(envelope["protocol"], INTERFACE_PROTOCOL_V1);
        assert_eq!(
            envelope["payload"]["attachments"],
            serde_json::json!([
                "images/example.png",
                {"path": "note.txt", "line_start": 2, "line_end": 3,
                 "expected_sha256": "05".repeat(32)}
            ])
        );
    }

    fn preview_tool(arguments: String) -> ToolView {
        ToolView {
            turn_id: TurnId::new("preview-test-turn").unwrap(),
            attempt_id: ModelAttemptId::new("preview-test-attempt").unwrap(),
            tool_call_id: ToolCallId::new("preview-test-call").unwrap(),
            intent_digest: "preview-test-digest".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: "test".to_owned(),
            operation: "workspace.managed_mutation.v1".to_owned(),
            arguments,
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::ApprovalPending,
            outcome: None,
        }
    }

    #[test]
    fn utf8_item_page_rejects_limit_that_cannot_fit_the_next_scalar() {
        let serialized = r#"{"answer":"🧭"}"#;
        let scalar_start = serialized.find('🧭').unwrap();

        assert_eq!(utf8_page_end(serialized, 0, 1), Ok(1));
        assert!(matches!(
            utf8_page_end(serialized, scalar_start, 1),
            Err(InterfaceError::InvalidItemReadLimit)
        ));
        assert!(matches!(
            utf8_page_end(serialized, scalar_start, 3),
            Err(InterfaceError::InvalidItemReadLimit)
        ));
        assert_eq!(
            utf8_page_end(serialized, scalar_start, 4),
            Ok(scalar_start + 4)
        );
    }

    #[test]
    fn committed_empty_assistant_items_are_readable_without_becoming_visible_items() {
        use codepursuit_core::SemanticLedgerEntry;
        use codepursuit_protocol::AssistantItemId;

        let session_id = SessionId::new("n25-empty-item-session").unwrap();
        let turn_id = TurnId::new("n25-empty-item-turn").unwrap();
        let projection = SessionState::new(session_id);

        let empty_item_ids = [
            "runtime:0:attempt:1:assistant",
            "runtime:0:attempt:2:assistant",
            "runtime:35:attempt:1:assistant",
            "runtime:35:attempt:2:assistant",
            "runtime:35:attempt:3:assistant",
        ];
        let empty_items = empty_item_ids
            .iter()
            .enumerate()
            .map(
                |(index, assistant_item_id)| SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: turn_id.clone(),
                    attempt_id: ModelAttemptId::new(format!("attempt-{index}")).unwrap(),
                    assistant_item_id: AssistantItemId::new(*assistant_item_id).unwrap(),
                    text: String::new(),
                    continuation: None,
                },
            );
        let middle_item_id = AssistantItemId::new("committed-middle-answer").unwrap();
        let final_item_id = AssistantItemId::new("committed-final-answer").unwrap();
        let mut ledger = empty_items.collect::<Vec<_>>();
        ledger.extend([
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn_id.clone(),
                attempt_id: ModelAttemptId::new("committed-middle-attempt").unwrap(),
                assistant_item_id: middle_item_id.clone(),
                text: "committed intermediate text".to_owned(),
                continuation: None,
            },
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn_id.clone(),
                attempt_id: ModelAttemptId::new("committed-final-attempt").unwrap(),
                assistant_item_id: final_item_id.clone(),
                text: "final answer".to_owned(),
                continuation: None,
            },
        ]);
        let view = ProductView::new(&projection, &ledger, EventSequence(7));

        for assistant_item_id in empty_item_ids {
            let content = find_committed_item(
                &view,
                &turn_id,
                &ItemSelector::Assistant {
                    assistant_item_id: AssistantItemId::new(assistant_item_id).unwrap(),
                },
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(content).unwrap()["value"]["text"],
                "",
                "a committed empty assistant item must produce a readable empty payload"
            );
        }

        for (assistant_item_id, expected_text) in [
            (middle_item_id, "committed intermediate text"),
            (final_item_id, "final answer"),
        ] {
            let content = find_committed_item(
                &view,
                &turn_id,
                &ItemSelector::Assistant { assistant_item_id },
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(content).unwrap()["value"]["text"],
                expected_text
            );
        }
        assert_eq!(
            view.items
                .iter()
                .filter(|item| matches!(&item.content, ProductViewContent::Assistant { .. }))
                .count(),
            2
        );
        assert!(view.items.iter().all(|item| !matches!(
            &item.content,
            ProductViewContent::Assistant { text, .. } if text.is_empty()
        )));
        assert_eq!(
            find_committed_item(
                &view,
                &turn_id,
                &ItemSelector::Assistant {
                    assistant_item_id: AssistantItemId::new("unknown-assistant").unwrap(),
                },
            ),
            Err(InterfaceError::ItemNotFound)
        );
    }

    #[test]
    fn encoded_oversized_preview_is_downgraded_without_truncating_text() {
        let preview = ManagedPreview {
            status: ManagedPreviewStatus::Text,
            workspace_id: Some(
                codepursuit_protocol::WorkspaceId::new("preview-test-workspace").unwrap(),
            ),
            operation: "replace".to_owned(),
            path: "note.txt".to_owned(),
            destination: None,
            base: None,
            proposed: None,
            before_text: Some("\\".repeat(66_000)),
            after_text: Some("new".to_owned()),
            reason: None,
        };
        let tool = preview_tool("{}".to_owned());
        let line = encode_approval_preview_reply(
            PreviewReplyContext {
                session_id: SessionId::new("preview-test-session").unwrap(),
                turn_id: Some(TurnId::new("preview-test-turn").unwrap()),
                cursor: EventSequence(4),
            },
            ApprovalPreviewPayloadOut {
                command_id: CommandId::new("preview-test-command").unwrap(),
                revision: Revision(8),
                approval_id: ApprovalId::new("preview-test-approval").unwrap(),
                intent_digest: "preview-test-digest".to_owned(),
                tool: &tool,
                managed_preview: Some(preview),
            },
        )
        .unwrap();
        assert!(line.len() <= MAX_INTERFACE_JSONL_BYTES);
        let envelope: InterfaceEnvelope = serde_json::from_str(&line).unwrap();
        assert_eq!(envelope.kind, APPROVAL_PREVIEW);
        assert_eq!(envelope.payload["managed_preview"]["status"], "unavailable");
        assert_eq!(envelope.payload["managed_preview"]["reason"], "too_large");
        assert!(
            envelope.payload["managed_preview"]
                .get("before_text")
                .is_none()
        );
        assert!(
            envelope.payload["managed_preview"]
                .get("after_text")
                .is_none()
        );

        let oversized_tool = preview_tool("x".repeat(MAX_INTERFACE_JSONL_BYTES));
        let oversized = encode_approval_preview_reply(
            PreviewReplyContext {
                session_id: SessionId::new("preview-test-session").unwrap(),
                turn_id: Some(TurnId::new("preview-test-turn").unwrap()),
                cursor: EventSequence(4),
            },
            ApprovalPreviewPayloadOut {
                command_id: CommandId::new("preview-test-command").unwrap(),
                revision: Revision(8),
                approval_id: ApprovalId::new("preview-test-approval").unwrap(),
                intent_digest: "preview-test-digest".to_owned(),
                tool: &oversized_tool,
                managed_preview: None,
            },
        );
        assert!(matches!(oversized, Err(InterfaceError::QueryReplyTooLarge)));
    }
}
