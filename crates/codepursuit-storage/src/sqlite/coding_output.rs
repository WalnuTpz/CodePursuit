use super::research_result::{
    decode_research_event, open_research_database, query_attempt_effect, read_child_descriptor,
    read_child_start_sequence,
};
use super::*;
use codepursuit_core::{ReducerEvent, ToolEffectPhase, ToolIntent};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalRejectionFeedback, EffectOutcome, ToolResultContent,
};
use std::collections::HashMap;

// Walk this Session's sequence from the original start through the parent's
// observed upper bound, stopping at the first terminal or different Turn.
const CHILD_END_SQL: &str = "SELECT sequence, turn_id, payload_json FROM execution_events
    WHERE session_id = ?1 AND sequence > ?2 AND sequence <= ?4
      AND (turn_id != ?3 OR json_extract(payload_json, '$.kind') IN
           ('TurnCommitted', 'TurnInterrupted', 'TurnFailed', 'RecoveryRequired'))
    ORDER BY sequence LIMIT 1";

const CHILD_APPROVAL_FEEDBACK_SQL: &str = "SELECT payload_json FROM execution_events
    WHERE session_id = ?1 AND sequence > ?2 AND sequence <= ?3 AND turn_id = ?4
      AND json_extract(payload_json, '$.kind') = 'ToolApprovalResolved'
    ORDER BY sequence";

// These queries return identities, rather than every call's arguments and
// results. Only the selected intent and effect outcome are decoded below.
const CHECK_REGISTRATIONS_SQL: &str = "SELECT
        json_extract(payload_json, '$.kind'),
        json_extract(payload_json, '$.payload.attempt_id'),
        COALESCE(json_extract(payload_json, '$.payload.proposal.tool_call_id'),
                 json_extract(payload_json, '$.payload.tool_call_id'))
    FROM execution_events
    WHERE session_id = ?1 AND turn_id = ?2 AND sequence > ?3 AND sequence <= ?4
      AND json_extract(payload_json, '$.kind') IN
          ('ModelAttemptStarted', 'ToolProposalRecorded', 'HookIntentRecorded')
    ORDER BY sequence";
const CHECK_ATTEMPT_SQL: &str = "SELECT sequence,
        json_extract(payload_json, '$.kind'),
        json_extract(payload_json, '$.payload.tool_call_id'),
        json_extract(payload_json, '$.payload.intent.normalized_operation'),
        json_extract(payload_json, '$.payload.intent.digest'),
        json_extract(payload_json, '$.payload.intent_digest'),
        json_extract(payload_json, '$.payload.effect_id')
    FROM execution_events
    WHERE session_id = ?1
      AND json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL
      AND json_extract(payload_json, '$.payload.attempt_id') = ?2
      AND sequence > ?3 AND sequence <= ?4 AND turn_id = ?5
      AND json_extract(payload_json, '$.kind') IN
          ('ToolIntentRecorded', 'HookIntentRecorded', 'ToolEffectPrepared')
    ORDER BY sequence";
const CHECK_PHASE_SQL: &str = "SELECT payload_json FROM execution_events
    WHERE session_id = ?1
      AND json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL
      AND json_extract(payload_json, '$.payload.attempt_id') = ?2
      AND sequence > ?3 AND sequence <= ?4 AND turn_id = ?5
      AND json_extract(payload_json, '$.payload.tool_call_id') = ?6
      AND json_extract(payload_json, '$.payload.intent_digest') = ?7
      AND json_extract(payload_json, '$.payload.effect_id') = ?8
      AND json_extract(payload_json, '$.kind') IN
          ('ToolEffectExecutionStarted', 'ToolEffectOutcomeRecorded')
    ORDER BY sequence";

#[derive(Clone, PartialEq, Eq)]
pub struct CodingInvocation {
    pub parent_session_id: SessionId,
    pub parent_turn_id: TurnId,
    pub intent: ToolIntent,
    pub result: ToolResult,
    pub outcome: EffectOutcome,
}

impl fmt::Debug for CodingInvocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodingInvocation")
            .field("parent_session_id", &self.parent_session_id)
            .field("parent_turn_id", &self.parent_turn_id)
            .field("intent", &"<redacted>")
            .field("result", &"<redacted>")
            .field("outcome", &self.outcome)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct CodingCheckOutputRequest<'a> {
    pub child_session: &'a SessionId,
    pub start_command: &'a CommandId,
    pub expected_turn: &'a TurnId,
    pub attempt_id: &'a ModelAttemptId,
    pub effect_id: &'a EffectId,
    pub stream: ToolOutputStream,
    pub offset: u64,
    pub max_bytes: u32,
    pub observed_end_sequence: EventSequence,
}

#[derive(Debug, Clone)]
pub struct CodingCheckRecordRequest<'a> {
    pub child_session: &'a SessionId,
    pub start_command: &'a CommandId,
    pub expected_turn: &'a TurnId,
    pub observed_end_sequence: EventSequence,
    pub check_index: u64,
}

#[derive(Debug, Clone)]
pub struct CodingApprovalFeedbackRequest<'a> {
    pub child_session: &'a SessionId,
    pub start_command: &'a CommandId,
    pub expected_turn: &'a TurnId,
    pub observed_end_sequence: EventSequence,
}

#[derive(Clone, PartialEq, Eq)]
pub struct CodingApprovalFeedback {
    pub descriptor: SessionDescriptor,
    pub feedback: Vec<ApprovalRejectionFeedback>,
}

impl fmt::Debug for CodingApprovalFeedback {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodingApprovalFeedback")
            .field("descriptor", &self.descriptor)
            .field("feedback", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CodingCheckRecord {
    pub descriptor: SessionDescriptor,
    pub intent: ToolIntent,
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub effect_id: EffectId,
    pub phase: ToolEffectPhase,
    pub result: Option<ToolResult>,
    pub record_count: usize,
}

impl fmt::Debug for CodingCheckRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodingCheckRecord")
            .field("descriptor", &self.descriptor)
            .field("intent", &"<redacted>")
            .field("turn_id", &self.turn_id)
            .field("attempt_id", &self.attempt_id)
            .field("effect_id", &self.effect_id)
            .field("phase", &self.phase)
            .field("result", &"<redacted>")
            .field("record_count", &self.record_count)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CodingCheckOutput {
    pub descriptor: SessionDescriptor,
    pub intent: ToolIntent,
    pub outcome: EffectOutcome,
    pub capture_end: Option<String>,
    pub page: ToolOutputPage,
}

impl fmt::Debug for CodingCheckOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodingCheckOutput")
            .field("descriptor", &self.descriptor)
            .field("intent", &"<redacted>")
            .field("outcome", &self.outcome)
            .field("capture_end", &self.capture_end)
            .field("page", &self.page)
            .finish()
    }
}

fn invocation_unavailable(detail: &str) -> SqliteJournalError {
    SqliteJournalError::CodingInvocationUnavailable {
        detail: detail.to_owned(),
    }
}

fn check_unavailable(detail: &str) -> SqliteJournalError {
    SqliteJournalError::CodingCheckOutputUnavailable {
        detail: detail.to_owned(),
    }
}

fn record_unavailable(detail: &str) -> SqliteJournalError {
    SqliteJournalError::CodingCheckRecordUnavailable {
        detail: detail.to_owned(),
    }
}

fn child_end_sequence(
    connection: &Connection,
    session: &SessionId,
    turn: &TurnId,
    start: i64,
    observed_end: i64,
    unavailable: impl Fn(&str) -> SqliteJournalError,
) -> Result<Option<i64>, SqliteJournalError> {
    let end = connection
        .query_row(
            CHILD_END_SQL,
            params![session.as_str(), start, turn.as_str(), observed_end],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    if let Some((sequence, end_turn, payload)) = end {
        let boundary = decode_research_event(&payload)?;
        let valid_boundary = if end_turn == turn.as_str() {
            matches!(
                boundary,
                ReducerEvent::TurnCommitted
                    | ReducerEvent::TurnInterrupted
                    | ReducerEvent::TurnFailed { .. }
                    | ReducerEvent::RecoveryRequired
            )
        } else {
            matches!(boundary, ReducerEvent::TurnStarted { turn_id } if turn_id.as_str() == end_turn)
        };
        if !valid_boundary {
            return Err(unavailable("invalid original Turn boundary"));
        }
        Ok(Some(sequence))
    } else {
        Ok(None)
    }
}

/// Read committed denial notes from one confirmed child invocation.
pub fn read_coding_approval_feedback(
    child_db: impl AsRef<Path>,
    request: CodingApprovalFeedbackRequest<'_>,
) -> Result<CodingApprovalFeedback, SqliteJournalError> {
    let mut connection = open_research_database(child_db.as_ref())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&transaction)?;
    let descriptor = read_child_descriptor(&transaction, request.child_session)?;
    let start = read_child_start_sequence(
        &transaction,
        request.child_session,
        request.start_command,
        request.expected_turn,
        invocation_unavailable,
    )?;
    let observed_end = to_sqlite_u64(
        request.observed_end_sequence.0,
        "coding invocation observed event sequence",
    )?;
    if start > observed_end {
        return Err(invocation_unavailable(
            "original observed range ends before the Turn start",
        ));
    }
    let end = child_end_sequence(
        &transaction,
        request.child_session,
        request.expected_turn,
        start,
        observed_end,
        invocation_unavailable,
    )?
    .map_or(observed_end, |boundary| boundary - 1);
    let mut feedback = Vec::new();
    {
        let mut statement = transaction
            .prepare(CHILD_APPROVAL_FEEDBACK_SQL)
            .map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![
                request.child_session.as_str(),
                start,
                end,
                request.expected_turn.as_str(),
            ])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let payload: String = row.get(0).map_err(map_sqlite)?;
            if let ReducerEvent::ToolApprovalResolved {
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                decision: ApprovalDecision::Deny,
                rejection_note: Some(note),
            } = decode_research_event(&payload)?
            {
                feedback.push(ApprovalRejectionFeedback {
                    source_session_id: request.child_session.clone(),
                    source_turn_id: request.expected_turn.clone(),
                    source_attempt_id: attempt_id,
                    source_tool_call_id: tool_call_id,
                    source_approval_id: approval_id,
                    source_intent_digest: intent_digest.as_str().to_owned(),
                    note,
                });
            }
        }
    }
    transaction.commit().map_err(map_sqlite)?;
    Ok(CodingApprovalFeedback {
        descriptor,
        feedback,
    })
}

impl ToolOutputStore {
    /// Read the original committed coding launch in this handle's Session.
    pub fn read_coding_invocation(
        &self,
        attempt_id: &ModelAttemptId,
        effect_id: &EffectId,
    ) -> Result<CodingInvocation, SqliteJournalError> {
        let mut connection = open_research_database(&self.database_path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&transaction)?;
        let matched = query_attempt_effect(
            &transaction,
            &self.session_id,
            attempt_id,
            effect_id,
            None,
            invocation_unavailable,
        )?;
        if matched.intent.normalized_operation() != "agent.coding" {
            return Err(invocation_unavailable(
                "effect belongs to a different tool operation",
            ));
        }
        if !matched.committed {
            return Err(invocation_unavailable(
                "coding effect has no matching committed outcome",
            ));
        }
        if !matches!(
            matched.observed.outcome,
            EffectOutcome::Applied | EffectOutcome::Failed | EffectOutcome::Cancelled
        ) {
            return Err(invocation_unavailable(
                "coding effect has no supported known outcome",
            ));
        }
        let result = matched
            .observed
            .result
            .ok_or_else(|| invocation_unavailable("coding effect has no original result"))?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(CodingInvocation {
            parent_session_id: self.session_id.clone(),
            parent_turn_id: matched.parent_turn_id,
            intent: matched.intent,
            result,
            outcome: matched.observed.outcome,
        })
    }
}

/// Validate the confirmed, stopped invocation whose current files are being inspected.
/// Only this invocation's sequence range is decoded; no Session replay or deletion scan.
pub fn read_stopped_coding_descriptor(
    child_db: impl AsRef<Path>,
    task: &BackgroundCodingTask,
) -> Result<SessionDescriptor, SqliteJournalError> {
    let child = SessionId::new(task.spec.child_session_id.clone())
        .map_err(|error| check_unavailable(&error.to_string()))?;
    let command = CommandId::new(task.spec.start_command_id.clone())
        .map_err(|error| check_unavailable(&error.to_string()))?;
    let turn = TurnId::new(task.spec.child_turn_id.clone())
        .map_err(|error| check_unavailable(&error.to_string()))?;
    let end = task
        .observed_end_sequence
        .ok_or_else(|| check_unavailable("task has no confirmed observation end"))?;
    let mut connection = open_research_database(child_db.as_ref())?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&tx)?;
    let descriptor = read_child_descriptor(&tx, &child)?;
    let cursor: i64 = tx
        .query_row(
            "SELECT last_event_sequence FROM runtime_projection WHERE session_id = ?1",
            [child.as_str()],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    if cursor != to_sqlite_u64(end, "coding preview end")? {
        return Err(check_unavailable(
            "child has advanced beyond this task; select its current task",
        ));
    }
    let start = read_child_start_sequence(&tx, &child, &command, &turn, check_unavailable)?;
    if task.start_sequence != Some(from_sqlite_u64(start, "coding preview start")?) {
        return Err(check_unavailable(
            "task start does not match its child Turn",
        ));
    }
    let mut pending = std::collections::HashSet::new();
    let mut mutations = std::collections::HashSet::new();
    let mut unknown = false;
    let mut terminal = false;
    {
        let mut statement = tx.prepare("SELECT turn_id, payload_json FROM execution_events WHERE session_id = ?1 AND sequence > ?2 AND sequence <= ?3 ORDER BY sequence").map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![child.as_str(), start, cursor])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let actual_turn: String = row.get(0).map_err(map_sqlite)?;
            if actual_turn != turn.as_str() {
                return Err(check_unavailable("child observation contains another Turn"));
            }
            let json: String = row.get(1).map_err(map_sqlite)?;
            match decode_research_event(&json)? {
                ReducerEvent::ToolEffectPrepared {
                    attempt_id,
                    tool_call_id,
                    ..
                }
                | ReducerEvent::ToolEffectExecutionStarted {
                    attempt_id,
                    tool_call_id,
                    ..
                } => {
                    pending.insert((attempt_id, tool_call_id));
                }
                ReducerEvent::ToolOutcomeCommitted {
                    attempt_id,
                    tool_call_id,
                    ..
                } => {
                    pending.remove(&(attempt_id, tool_call_id));
                }
                ReducerEvent::ToolEffectOutcomeRecorded {
                    outcome: EffectOutcome::OutcomeUnknown,
                    ..
                } => {
                    unknown = true;
                }
                ReducerEvent::WorkspaceMutationPrepared { record } => {
                    mutations.insert(record.mutation_id().clone());
                }
                ReducerEvent::WorkspaceMutationFinalized { mutation_id }
                | ReducerEvent::WorkspaceMutationConflictRecorded { mutation_id, .. } => {
                    mutations.remove(&mutation_id);
                }
                ReducerEvent::WorkspaceMutationRecoveryRequired { .. }
                | ReducerEvent::RecoveryRequired => {
                    unknown = true;
                }
                ReducerEvent::TurnCommitted
                | ReducerEvent::TurnInterrupted
                | ReducerEvent::TurnFailed { .. } => {
                    terminal = true;
                }
                _ => {}
            }
        }
    }
    if !terminal || unknown || !pending.is_empty() || !mutations.is_empty() {
        return Err(check_unavailable(
            "child has no known stopped Turn or has unresolved effects",
        ));
    }
    tx.commit().map_err(map_sqlite)?;
    Ok(descriptor)
}

/// Read one retained verification stream from the original child invocation.
pub fn read_coding_check_output(
    child_db: impl AsRef<Path>,
    child_cas: impl AsRef<Path>,
    request: CodingCheckOutputRequest<'_>,
) -> Result<CodingCheckOutput, SqliteJournalError> {
    validate_tool_output_page_size(request.max_bytes)?;
    let mut connection = open_research_database(child_db.as_ref())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&transaction)?;
    let observed_end = to_sqlite_u64(
        request.observed_end_sequence.0,
        "coding invocation observed event sequence",
    )?;
    let descriptor = read_child_descriptor(&transaction, request.child_session)?;
    let start = read_child_start_sequence(
        &transaction,
        request.child_session,
        request.start_command,
        request.expected_turn,
        check_unavailable,
    )?;
    if start >= observed_end {
        return Err(check_unavailable(
            "original observed range ends at or before the Turn start",
        ));
    }
    let matched = query_attempt_effect(
        &transaction,
        request.child_session,
        request.attempt_id,
        request.effect_id,
        Some(observed_end),
        check_unavailable,
    )?;
    if matched.parent_turn_id != *request.expected_turn || matched.intent_sequence <= start {
        return Err(check_unavailable(
            "check is outside the original Turn's start",
        ));
    }
    if let Some(end) = child_end_sequence(
        &transaction,
        request.child_session,
        request.expected_turn,
        start,
        observed_end,
        check_unavailable,
    )? && matched.effect_sequence >= end
    {
        return Err(check_unavailable(
            "check is outside the original Turn's end",
        ));
    }
    if matched.intent.normalized_operation() != "verification.run" {
        return Err(check_unavailable("effect is not a verification.run check"));
    }
    if matched.observed.outcome == EffectOutcome::OutcomeUnknown {
        return Err(check_unavailable("check outcome is unknown"));
    }
    let result = matched
        .observed
        .result
        .as_ref()
        .ok_or_else(|| check_unavailable("check effect has no original result"))?;
    let reference = result
        .output_references()
        .iter()
        .find(|reference| reference.stream == request.stream)
        .ok_or_else(|| SqliteJournalError::ToolOutputNotFound {
            attempt_id: request.attempt_id.clone(),
            effect_id: request.effect_id.clone(),
            stream: request.stream,
        })?;
    let (row, recorded_event_sequence) = query_tool_output_row(
        &transaction,
        request.child_session,
        request.attempt_id,
        request.effect_id,
        request.stream,
        Some(request.observed_end_sequence.0),
    )?
    .ok_or_else(|| SqliteJournalError::ToolOutputNotFound {
        attempt_id: request.attempt_id.clone(),
        effect_id: request.effect_id.clone(),
        stream: request.stream,
    })?;
    if recorded_event_sequence != matched.effect_sequence
        || row.digest != reference.digest
        || from_sqlite_u64(row.stored_bytes, "tool output size")? != reference.stored_bytes
        || from_sqlite_u64(row.head_bytes, "tool output head size")? != reference.head_bytes
        || from_sqlite_u64(row.unavailable_bytes, "tool output unavailable size")?
            != reference.unavailable_bytes
        || row.sensitivity != tool_result_sensitivity_as_str(result.sensitivity())
    {
        return Err(SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "output reference does not match its owning effect row".to_owned(),
        });
    }
    let capture_end = match result.content() {
        ToolResultContent::Json(json) => {
            let value: serde_json::Value =
                serde_json::from_str(json).map_err(|error| SqliteJournalError::Codec {
                    detail: error.to_string(),
                })?;
            let name = match request.stream {
                ToolOutputStream::Stdout => "stdout_capture_end",
                ToolOutputStream::Stderr => "stderr_capture_end",
            };
            value
                .get(name)
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        }
        ToolResultContent::Text(_) => None,
    };
    let page = page_tool_output_row(row, request.offset, request.max_bytes, || {
        open_bound_cas_store(&transaction, child_cas.as_ref())
    })?;
    transaction.commit().map_err(map_sqlite)?;
    Ok(CodingCheckOutput {
        descriptor,
        intent: matched.intent,
        outcome: matched.observed.outcome,
        capture_end,
        page,
    })
}

struct CheckCall {
    id: String,
    intent: Option<(i64, String)>,
    effects: Vec<(i64, String)>,
}

struct CheckAttempt {
    id: String,
    calls: Vec<CheckCall>,
}

struct SelectedCheck {
    attempt: String,
    call: String,
    digest: String,
    intent_sequence: i64,
    effect: String,
    prepared_sequence: i64,
}

/// Read one check as observed in the original child invocation, without CAS.
pub fn read_coding_check_record(
    child_db: impl AsRef<Path>,
    request: CodingCheckRecordRequest<'_>,
) -> Result<CodingCheckRecord, SqliteJournalError> {
    let mut connection = open_research_database(child_db.as_ref())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&transaction)?;
    let observed_end = to_sqlite_u64(
        request.observed_end_sequence.0,
        "coding invocation observed event sequence",
    )?;
    let descriptor = read_child_descriptor(&transaction, request.child_session)?;
    let start = read_child_start_sequence(
        &transaction,
        request.child_session,
        request.start_command,
        request.expected_turn,
        record_unavailable,
    )?;
    if start >= observed_end {
        return Err(record_unavailable(
            "original observed range ends at or before the Turn start",
        ));
    }
    let end = child_end_sequence(
        &transaction,
        request.child_session,
        request.expected_turn,
        start,
        observed_end,
        record_unavailable,
    )?
    .map_or(observed_end, |boundary| boundary - 1);

    let mut attempts = Vec::<CheckAttempt>::new();
    let mut attempt_positions = HashMap::<String, usize>::new();
    {
        let mut statement = transaction
            .prepare(CHECK_REGISTRATIONS_SQL)
            .map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![
                request.child_session.as_str(),
                request.expected_turn.as_str(),
                start,
                end,
            ])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let kind: String = row.get(0).map_err(map_sqlite)?;
            let attempt: String = row.get(1).map_err(map_sqlite)?;
            if kind == "ModelAttemptStarted" {
                attempt_positions.insert(attempt.clone(), attempts.len());
                attempts.push(CheckAttempt {
                    id: attempt,
                    calls: Vec::new(),
                });
            } else {
                let position = attempt_positions
                    .get(&attempt)
                    .ok_or_else(|| record_unavailable("call has no original model attempt"))?;
                attempts[*position].calls.push(CheckCall {
                    id: row.get(2).map_err(map_sqlite)?,
                    intent: None,
                    effects: Vec::new(),
                });
            }
        }
    }

    let mut selected = None;
    let mut record_count = 0usize;
    let mut statement = transaction.prepare(CHECK_ATTEMPT_SQL).map_err(map_sqlite)?;
    for attempt in &mut attempts {
        let call_positions: HashMap<String, usize> = attempt
            .calls
            .iter()
            .enumerate()
            .map(|(position, call)| (call.id.clone(), position))
            .collect();
        let mut rows = statement
            .query(params![
                request.child_session.as_str(),
                &attempt.id,
                start,
                end,
                request.expected_turn.as_str(),
            ])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let sequence: i64 = row.get(0).map_err(map_sqlite)?;
            let kind: String = row.get(1).map_err(map_sqlite)?;
            let call_id: String = row.get(2).map_err(map_sqlite)?;
            let position = call_positions
                .get(&call_id)
                .ok_or_else(|| record_unavailable("intent or effect has no registered call"))?;
            let call = &mut attempt.calls[*position];
            if kind == "ToolEffectPrepared" {
                if let Some((_, intent_digest)) = &call.intent {
                    let digest: String = row.get(5).map_err(map_sqlite)?;
                    if &digest != intent_digest {
                        return Err(record_unavailable("prepared effect has a different intent"));
                    }
                    call.effects
                        .push((sequence, row.get(6).map_err(map_sqlite)?));
                }
            } else {
                let operation: String = row.get(3).map_err(map_sqlite)?;
                if operation == "verification.run" {
                    call.intent = Some((sequence, row.get(4).map_err(map_sqlite)?));
                }
            }
        }
        for call in &attempt.calls {
            if let Some((intent_sequence, digest)) = &call.intent {
                for (prepared_sequence, effect) in &call.effects {
                    if u64::try_from(record_count).ok() == Some(request.check_index) {
                        selected = Some(SelectedCheck {
                            attempt: attempt.id.clone(),
                            call: call.id.clone(),
                            digest: digest.clone(),
                            intent_sequence: *intent_sequence,
                            effect: effect.clone(),
                            prepared_sequence: *prepared_sequence,
                        });
                    }
                    record_count += 1;
                }
            }
        }
    }
    drop(statement);
    let selected = selected.ok_or_else(|| {
        record_unavailable(&format!(
            "check index {} is outside the original {record_count} records",
            request.check_index
        ))
    })?;
    let payload: String = transaction
        .query_row(
            "SELECT payload_json FROM execution_events WHERE session_id = ?1 AND sequence = ?2",
            params![request.child_session.as_str(), selected.intent_sequence],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    let intent = match decode_research_event(&payload)? {
        ReducerEvent::ToolIntentRecorded { intent, .. }
        | ReducerEvent::HookIntentRecorded { intent, .. } => intent,
        _ => return Err(record_unavailable("check has no canonical intent")),
    };
    if intent.normalized_operation() != "verification.run"
        || intent.tool_call_id().as_str() != selected.call
        || intent.digest().as_str() != selected.digest
        || !intent
            .effects()
            .iter()
            .any(|effect| effect.effect_id().as_str() == selected.effect)
    {
        return Err(record_unavailable(
            "check does not match its canonical intent",
        ));
    }

    let mut phase = ToolEffectPhase::Prepared;
    let mut result = None;
    {
        let mut statement = transaction.prepare(CHECK_PHASE_SQL).map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![
                request.child_session.as_str(),
                &selected.attempt,
                selected.prepared_sequence,
                end,
                request.expected_turn.as_str(),
                &selected.call,
                &selected.digest,
                &selected.effect,
            ])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let payload: String = row.get(0).map_err(map_sqlite)?;
            match decode_research_event(&payload)? {
                ReducerEvent::ToolEffectExecutionStarted { .. } => {
                    phase = ToolEffectPhase::Started;
                }
                ReducerEvent::ToolEffectOutcomeRecorded {
                    outcome,
                    result: recorded_result,
                    ..
                } => {
                    phase = ToolEffectPhase::OutcomeRecorded(outcome);
                    result = recorded_result;
                }
                _ => unreachable!("the query selects only effect phase events"),
            }
        }
    }
    if result
        .as_ref()
        .is_some_and(|result| result.sensitivity() == ToolResultSensitivity::Sensitive)
    {
        return Err(SqliteJournalError::ToolOutputSensitive);
    }
    let attempt_id =
        ModelAttemptId::new(selected.attempt).map_err(|error| corrupt(error.to_string()))?;
    let effect_id = EffectId::new(selected.effect).map_err(|error| corrupt(error.to_string()))?;
    transaction.commit().map_err(map_sqlite)?;
    Ok(CodingCheckRecord {
        descriptor,
        intent,
        turn_id: request.expected_turn.clone(),
        attempt_id,
        effect_id,
        phase,
        result,
        record_count,
    })
}

#[cfg(test)]
mod tests {
    mod integration_history;

    use super::*;
    use crate::sqlite::research_result::ATTEMPT_EFFECT_SQL;
    use codepursuit_core::{
        AccountProfileIdentity, AuthorizationDecision, BUILTIN_TOOL_PRINCIPAL_ID_V1,
        EffectRecovery, PlannedEffect, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint, ToolPrincipal,
        ToolPrincipalKind, ToolProposal,
    };
    use codepursuit_protocol::{
        ApprovalDecision, ApprovalId, ToolCallId, ToolResultInjectionBoundary, WorkspaceId,
    };
    use tempfile::TempDir;

    #[test]
    fn coding_attempt_query_uses_existing_index() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE execution_events (
                    session_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                    command_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                    turn_id TEXT NOT NULL, payload_json TEXT NOT NULL,
                    PRIMARY KEY(session_id, sequence), UNIQUE(session_id, command_id, ordinal)
                ); {EXECUTION_EVENTS_BY_ATTEMPT_INDEX_SQL}"
            ))
            .unwrap();
        let attempt_sql = format!("EXPLAIN QUERY PLAN {ATTEMPT_EFFECT_SQL}");
        let mut statement = connection.prepare(&attempt_sql).unwrap();
        let attempt_plan: Vec<String> = statement
            .query_map(params!["session", "attempt"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let attempt_plan = attempt_plan.join("; ");
        assert!(
            attempt_plan.contains("execution_events_by_attempt"),
            "{attempt_plan}"
        );
        assert!(attempt_plan.contains("<expr>=?"), "{attempt_plan}");
        assert!(
            !attempt_plan.contains("SCAN") && !attempt_plan.contains("TEMP B-TREE"),
            "{attempt_plan}"
        );
    }

    #[test]
    fn coding_check_record_queries_use_existing_range_and_attempt_indexes() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE execution_events (
                    session_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                    command_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                    turn_id TEXT NOT NULL, payload_json TEXT NOT NULL,
                    PRIMARY KEY(session_id, sequence), UNIQUE(session_id, command_id, ordinal)
                ); {EXECUTION_EVENTS_BY_ATTEMPT_INDEX_SQL}"
            ))
            .unwrap();
        fn plan<P: rusqlite::Params>(connection: &Connection, sql: &str, params: P) -> String {
            connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(params, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("; ")
        }
        let registrations = plan(
            &connection,
            CHECK_REGISTRATIONS_SQL,
            params!["session", "turn", 10, 100],
        );
        assert!(
            registrations.contains("sqlite_autoindex_execution_events_1"),
            "{registrations}"
        );
        assert!(registrations.contains("sequence>?"), "{registrations}");
        assert!(registrations.contains("sequence<?"), "{registrations}");
        for actual in [
            plan(
                &connection,
                CHECK_ATTEMPT_SQL,
                params!["session", "attempt", 10, 100, "turn"],
            ),
            plan(
                &connection,
                CHECK_PHASE_SQL,
                params![
                    "session", "attempt", 10, 100, "turn", "call", "digest", "effect"
                ],
            ),
        ] {
            assert!(actual.contains("execution_events_by_attempt"), "{actual}");
            assert!(actual.contains("<expr>=?"), "{actual}");
            assert!(actual.contains("sequence>?"), "{actual}");
            assert!(actual.contains("sequence<?"), "{actual}");
            assert!(
                !actual.contains("SCAN") && !actual.contains("TEMP B-TREE"),
                "{actual}"
            );
        }
    }

    struct RecordFixture {
        _directory: TempDir,
        database: PathBuf,
        journal: SqliteRuntimeJournal,
        session: SessionId,
        serial: u64,
    }

    impl RecordFixture {
        fn new() -> Self {
            let directory = TempDir::new().unwrap();
            let database = directory.path().join("child.db");
            let session = SessionId::new("coding-record-session").unwrap();
            let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
            let descriptor = SessionDescriptor::new(
                ProviderTargetV1::new(
                    ProviderKind::new("fixture").unwrap(),
                    ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture").unwrap(),
                    AccountProfileIdentity::Anonymous,
                    ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
                    ProviderModelIdentity::new("fixture-model").unwrap(),
                    ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
                ),
                "{}",
            )
            .unwrap();
            journal.bind_session_descriptor(&descriptor).unwrap();
            Self {
                _directory: directory,
                database,
                journal,
                session,
                serial: 0,
            }
        }

        fn command_id(&mut self) -> CommandId {
            self.serial += 1;
            CommandId::new(format!("coding-record-command-{}", self.serial)).unwrap()
        }

        fn apply_with_id(
            &mut self,
            command: CommandId,
            action: ReducerAction,
            ledger: Vec<SemanticLedgerEntry>,
        ) -> EventSequence {
            let revision = self.journal.projection().revision();
            let reduction = reduce(
                self.journal.projection(),
                ReducerCommand {
                    expected_revision: revision,
                    action,
                },
            )
            .unwrap();
            self.journal
                .commit(command, revision, reduction, ledger)
                .unwrap();
            self.journal.last_event_sequence()
        }

        fn apply(
            &mut self,
            action: ReducerAction,
            ledger: Vec<SemanticLedgerEntry>,
        ) -> EventSequence {
            let command = self.command_id();
            self.apply_with_id(command, action, ledger)
        }

        fn start_turn(&mut self, label: &str) -> (TurnId, CommandId) {
            let turn = TurnId::new(format!("coding-record-turn-{label}")).unwrap();
            let command = self.command_id();
            self.apply_with_id(
                command.clone(),
                ReducerAction::StartTurn {
                    turn_id: turn.clone(),
                },
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn.clone(),
                    source: TurnInputSource::User,
                    input: label.to_owned(),
                    attachments: Vec::new(),
                }],
            );
            (turn, command)
        }

        fn start_attempt(
            &mut self,
            label: &str,
            calls: &[(&str, &str)],
        ) -> (ModelAttemptId, Vec<ToolIntent>) {
            let attempt = ModelAttemptId::new(format!("coding-record-attempt-{label}")).unwrap();
            self.apply(
                ReducerAction::StartModelAttempt {
                    attempt_id: attempt.clone(),
                },
                Vec::new(),
            );
            let proposals: Vec<_> = calls
                .iter()
                .map(|(call, operation)| {
                    let arguments = if *operation == "verification.run" {
                        format!(
                            r#"{{"schema_version":1,"argv":["printf","{call}"],"workspace_ids":["coding-record-workspace"],"cwd_workspace_id":"coding-record-workspace","cwd":null,"timeout_ms":30000,"filesystem_scope":"workspace","network_scope":"denied","baseline_files":[{{"workspace_id":"coding-record-workspace","path":"src/lib.rs"}}]}}"#
                        )
                    } else {
                        r#"{"schema_version":1,"path":"src/lib.rs","workspace_id":"coding-record-workspace"}"#.to_owned()
                    };
                    ToolProposal::new(
                        ToolCallId::new(*call).unwrap(),
                        *operation,
                        arguments,
                    )
                    .unwrap()
                })
                .collect();
            self.apply(
                ReducerAction::RecordProviderBatch {
                    attempt_id: attempt.clone(),
                    continuation_offer: None,
                    observation: None,
                    assistant_items: Vec::new(),
                    proposals: proposals.clone(),
                    usage: Vec::new(),
                    diagnostics: Vec::new(),
                    terminal: ProviderTerminal::completed(),
                },
                Vec::new(),
            );
            let intents: Vec<_> = proposals
                .iter()
                .map(|proposal| {
                    let verification = proposal.name() == "verification.run";
                    let resources = if verification {
                        vec![
                            "process:printf".to_owned(),
                            "workspace:coding-record-workspace:.:read-write".to_owned(),
                            "process_cwd:coding-record-workspace:.".to_owned(),
                            "workspace:coding-record-workspace:src/lib.rs:read".to_owned(),
                            "process_scope:filesystem=workspace:network=denied".to_owned(),
                        ]
                    } else {
                        vec!["workspace:coding-record-workspace:src/lib.rs:read".to_owned()]
                    };
                    ToolIntent::new(
                        proposal.tool_call_id().clone(),
                        ToolPrincipal::new(
                            ToolPrincipalKind::Builtin,
                            BUILTIN_TOOL_PRINCIPAL_ID_V1,
                            WorkspaceId::new("coding-record-workspace").unwrap(),
                        )
                        .unwrap(),
                        proposal.name(),
                        proposal.finalized_arguments(),
                        resources,
                        Vec::new(),
                        vec![PlannedEffect::new(
                            EffectId::new(format!(
                                "builtin-effect:{}",
                                proposal.tool_call_id().as_str()
                            ))
                            .unwrap(),
                            if verification {
                                EffectRecovery::ManualRecovery
                            } else {
                                EffectRecovery::SafeRetry
                            },
                        )],
                    )
                    .unwrap()
                })
                .collect();
            (attempt, intents)
        }

        fn authorize(
            &mut self,
            turn: &TurnId,
            attempt: &ModelAttemptId,
            intent: &ToolIntent,
            allowed: bool,
        ) {
            let proposal = ToolProposal::new(
                intent.tool_call_id().clone(),
                intent.normalized_operation(),
                intent.normalized_arguments(),
            )
            .unwrap();
            self.apply(
                ReducerAction::RecordToolIntent {
                    attempt_id: attempt.clone(),
                    intent: intent.clone(),
                },
                vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    proposal,
                    intent: intent.clone(),
                }],
            );
            self.apply(
                ReducerAction::ResolveToolAuthorization {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    decision: if allowed {
                        AuthorizationDecision::Allowed
                    } else {
                        AuthorizationDecision::Denied
                    },
                },
                Vec::new(),
            );
            if !allowed {
                return;
            }
            let approval =
                ApprovalId::new(format!("coding-record-approval-{}", self.serial)).unwrap();
            self.apply(
                ReducerAction::RequestToolApproval {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    approval_id: approval.clone(),
                },
                Vec::new(),
            );
            self.apply(
                ReducerAction::ResolveToolApproval {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    approval_id: approval.clone(),
                    decision: ApprovalDecision::AllowOnce,
                    rejection_note: None,
                },
                vec![SemanticLedgerEntry::ApprovalResolved {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    approval_id: approval,
                    decision: ApprovalDecision::AllowOnce,
                    rejection_note: None,
                }],
            );
        }

        fn deny_with_note(
            &mut self,
            turn: &TurnId,
            attempt: &ModelAttemptId,
            intent: &ToolIntent,
            note: &str,
        ) -> (EventSequence, EventSequence) {
            let proposal = ToolProposal::new(
                intent.tool_call_id().clone(),
                intent.normalized_operation(),
                intent.normalized_arguments(),
            )
            .unwrap();
            self.apply(
                ReducerAction::RecordToolIntent {
                    attempt_id: attempt.clone(),
                    intent: intent.clone(),
                },
                vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    proposal,
                    intent: intent.clone(),
                }],
            );
            self.apply(
                ReducerAction::ResolveToolAuthorization {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    decision: AuthorizationDecision::Allowed,
                },
                Vec::new(),
            );
            let approval =
                ApprovalId::new(format!("coding-denied-approval-{}", self.serial)).unwrap();
            let before = self.apply(
                ReducerAction::RequestToolApproval {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    approval_id: approval.clone(),
                },
                Vec::new(),
            );
            let resolved = self.apply(
                ReducerAction::ResolveToolApproval {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    approval_id: approval.clone(),
                    decision: ApprovalDecision::Deny,
                    rejection_note: Some(note.to_owned()),
                },
                vec![SemanticLedgerEntry::ApprovalResolved {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    approval_id: approval,
                    decision: ApprovalDecision::Deny,
                    rejection_note: Some(note.to_owned()),
                }],
            );
            (before, resolved)
        }

        fn prepare(&mut self, attempt: &ModelAttemptId, intent: &ToolIntent) -> EventSequence {
            self.apply(
                ReducerAction::PrepareToolEffect {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    effect_id: intent.effect().effect_id().clone(),
                },
                Vec::new(),
            )
        }

        fn start(&mut self, attempt: &ModelAttemptId, intent: &ToolIntent) -> EventSequence {
            self.apply(
                ReducerAction::StartToolEffect {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    effect_id: intent.effect().effect_id().clone(),
                },
                Vec::new(),
            )
        }

        fn outcome(
            &mut self,
            attempt: &ModelAttemptId,
            intent: &ToolIntent,
            outcome: EffectOutcome,
            result: Option<ToolResult>,
        ) -> EventSequence {
            self.apply(
                ReducerAction::RecordToolEffectOutcome {
                    attempt_id: attempt.clone(),
                    tool_call_id: intent.tool_call_id().clone(),
                    intent_digest: intent.digest().clone(),
                    effect_id: intent.effect().effect_id().clone(),
                    outcome,
                    result,
                },
                Vec::new(),
            )
        }

        fn commit_outcome(&mut self, turn: &TurnId, attempt: &ModelAttemptId, intent: &ToolIntent) {
            let revision = self.journal.projection().revision();
            let reduction = reduce(
                self.journal.projection(),
                ReducerCommand {
                    expected_revision: revision,
                    action: ReducerAction::CommitToolOutcome {
                        attempt_id: attempt.clone(),
                        tool_call_id: intent.tool_call_id().clone(),
                        intent_digest: intent.digest().clone(),
                    },
                },
            )
            .unwrap();
            let outcome = match reduction.events() {
                [ReducerEvent::ToolOutcomeCommitted { outcome, .. }] => outcome.clone(),
                events => panic!("expected a tool outcome, got {events:?}"),
            };
            let command = self.command_id();
            self.journal
                .commit(
                    command,
                    revision,
                    reduction,
                    vec![SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                        turn_id: turn.clone(),
                        attempt_id: attempt.clone(),
                        tool_call_id: intent.tool_call_id().clone(),
                        intent_digest: intent.digest().clone(),
                        outcome,
                    }],
                )
                .unwrap();
        }

        fn read(
            &self,
            turn: &TurnId,
            start: &CommandId,
            end: EventSequence,
            check_index: u64,
        ) -> Result<CodingCheckRecord, SqliteJournalError> {
            read_coding_check_record(
                &self.database,
                CodingCheckRecordRequest {
                    child_session: &self.session,
                    start_command: start,
                    expected_turn: turn,
                    observed_end_sequence: end,
                    check_index,
                },
            )
        }
    }

    fn record_result(value: &str, sensitivity: ToolResultSensitivity) -> ToolResult {
        ToolResult::json(
            value,
            sensitivity,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
    }

    fn preview_task(
        fixture: &RecordFixture,
        turn: &TurnId,
        command: &CommandId,
        start: EventSequence,
    ) -> BackgroundCodingTask {
        BackgroundCodingTask {
            spec: BackgroundCodingTaskSpec {
                task_id: "coding-task-000000000000000000000001".into(),
                child_session_id: fixture.session.as_str().into(),
                turn_id: "parent-turn".into(),
                attempt_id: "parent-attempt".into(),
                tool_call_id: "parent-call".into(),
                effect_id: "parent-effect".into(),
                intent_digest: "parent-digest".into(),
                task: "Inspect changed files".into(),
                acceptance: "Use the confirmed invocation".into(),
                model: "fixture-model".into(),
                effort: None,
                child_turn_id: turn.as_str().into(),
                start_command_id: command.as_str().into(),
                deadline_at_milliseconds: 600_000,
            },
            start_sequence: Some(start.0),
            observed_end_sequence: Some(fixture.journal.last_event_sequence().0),
            state: BackgroundCodingTaskState::Failed,
            terminal_json: None,
            parent_acknowledged_at_milliseconds: None,
            admitted_at_milliseconds: 0,
            updated_at_milliseconds: 1,
        }
    }

    #[test]
    fn coding_preview_requires_original_stopped_turn_and_rejects_later_child_activity() {
        let mut fixture = RecordFixture::new();
        let (turn, command) = fixture.start_turn("preview");
        let start = fixture.journal.last_event_sequence();
        let active = preview_task(&fixture, &turn, &command, start);
        assert!(
            read_stopped_coding_descriptor(&fixture.database, &active)
                .unwrap_err()
                .to_string()
                .contains("no known stopped Turn")
        );
        let (attempt, intents) = fixture.start_attempt("preview", &[("check", "verification.run")]);
        fixture.authorize(&turn, &attempt, &intents[0], true);
        fixture.prepare(&attempt, &intents[0]);
        fixture.start(&attempt, &intents[0]);
        fixture.outcome(&attempt, &intents[0], EffectOutcome::Failed, None);
        fixture.commit_outcome(&turn, &attempt, &intents[0]);
        fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());
        let stopped = preview_task(&fixture, &turn, &command, start);
        let before = fixture.journal.last_event_sequence();
        read_stopped_coding_descriptor(&fixture.database, &stopped).unwrap();
        assert_eq!(fixture.journal.last_event_sequence(), before);
        let mut wrong = stopped.clone();
        wrong.start_sequence = Some(start.0 + 1);
        assert!(
            read_stopped_coding_descriptor(&fixture.database, &wrong)
                .unwrap_err()
                .to_string()
                .contains("start does not match")
        );
        fixture.start_turn("next");
        assert!(
            read_stopped_coding_descriptor(&fixture.database, &stopped)
                .unwrap_err()
                .to_string()
                .contains("advanced beyond this task")
        );
    }

    #[test]
    fn coding_preview_preserves_unknown_effect_barrier() {
        let mut fixture = RecordFixture::new();
        let (turn, command) = fixture.start_turn("preview-unknown");
        let start = fixture.journal.last_event_sequence();
        let (attempt, intents) =
            fixture.start_attempt("preview-unknown", &[("check", "verification.run")]);
        fixture.authorize(&turn, &attempt, &intents[0], true);
        fixture.prepare(&attempt, &intents[0]);
        fixture.start(&attempt, &intents[0]);
        fixture.outcome(&attempt, &intents[0], EffectOutcome::OutcomeUnknown, None);
        fixture.commit_outcome(&turn, &attempt, &intents[0]);
        fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());
        let task = preview_task(&fixture, &turn, &command, start);
        assert!(
            read_stopped_coding_descriptor(&fixture.database, &task)
                .unwrap_err()
                .to_string()
                .contains("unresolved effects")
        );
    }

    #[test]
    fn coding_approval_feedback_reads_exact_long_note_only_from_confirmed_invocation() {
        let mut fixture = RecordFixture::new();
        let (old_turn, old_start) = fixture.start_turn("old-feedback");
        let (old_attempt, old_intents) =
            fixture.start_attempt("old-feedback", &[("old-call", "verification.run")]);
        fixture.deny_with_note(&old_turn, &old_attempt, &old_intents[0], "OLD NOTE");
        fixture.commit_outcome(&old_turn, &old_attempt, &old_intents[0]);
        fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());

        let (turn, start) = fixture.start_turn("current-feedback");
        let (attempt, intents) =
            fixture.start_attempt("current-feedback", &[("current-call", "verification.run")]);
        let note = format!(
            "{}终",
            "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES - "终".len())
        );
        let (before, resolved) = fixture.deny_with_note(&turn, &attempt, &intents[0], &note);
        let request = |end| CodingApprovalFeedbackRequest {
            child_session: &fixture.session,
            start_command: &start,
            expected_turn: &turn,
            observed_end_sequence: end,
        };
        assert!(
            read_coding_approval_feedback(&fixture.database, request(before))
                .unwrap()
                .feedback
                .is_empty()
        );
        let original = read_coding_approval_feedback(&fixture.database, request(resolved)).unwrap();
        assert_eq!(original.feedback.len(), 1);
        assert_eq!(original.feedback[0].note, note);
        assert_eq!(original.feedback[0].source_session_id, fixture.session);
        assert_eq!(original.feedback[0].source_turn_id, turn);
        assert_eq!(original.feedback[0].source_attempt_id, attempt);
        assert_eq!(
            &original.feedback[0].source_tool_call_id,
            intents[0].tool_call_id()
        );
        assert_eq!(
            original.feedback[0].source_intent_digest,
            intents[0].digest().as_str()
        );
        fixture.commit_outcome(&turn, &attempt, &intents[0]);
        fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());

        let (later_turn, later_start) = fixture.start_turn("later-feedback");
        let (later_attempt, later_intents) =
            fixture.start_attempt("later-feedback", &[("later-call", "verification.run")]);
        fixture.deny_with_note(&later_turn, &later_attempt, &later_intents[0], "LATER NOTE");
        let later_end = fixture.journal.last_event_sequence();
        let current = read_coding_approval_feedback(
            &fixture.database,
            CodingApprovalFeedbackRequest {
                child_session: &fixture.session,
                start_command: &start,
                expected_turn: &turn,
                observed_end_sequence: later_end,
            },
        )
        .unwrap();
        assert_eq!(current.feedback, original.feedback);
        let previous = read_coding_approval_feedback(
            &fixture.database,
            CodingApprovalFeedbackRequest {
                child_session: &fixture.session,
                start_command: &old_start,
                expected_turn: &old_turn,
                observed_end_sequence: later_end,
            },
        )
        .unwrap();
        assert_eq!(previous.feedback.len(), 1);
        assert_eq!(previous.feedback[0].note, "OLD NOTE");
        assert!(
            read_coding_approval_feedback(
                &fixture.database,
                CodingApprovalFeedbackRequest {
                    child_session: &fixture.session,
                    start_command: &later_start,
                    expected_turn: &turn,
                    observed_end_sequence: later_end,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn coding_check_record_keeps_ninth_and_interleaved_call_order_within_original_turn() {
        let mut fixture = RecordFixture::new();
        for index in 0..16 {
            fixture.start_turn(&format!("before-{index}"));
            fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());
        }
        let (turn, start) = fixture.start_turn("original");
        let calls = [
            ("read-0", "workspace.read"),
            ("check-0", "verification.run"),
            ("check-1", "verification.run"),
            ("check-2", "verification.run"),
            ("check-3", "verification.run"),
            ("unprepared", "verification.run"),
            ("read-1", "workspace.read"),
            ("check-4", "verification.run"),
            ("check-5", "verification.run"),
            ("check-6", "verification.run"),
            ("check-7", "verification.run"),
            ("check-8", "verification.run"),
        ];
        let (attempt, intents) = fixture.start_attempt("original", &calls);
        let mut observed_eight = EventSequence(0);
        for intent in &intents {
            if intent.tool_call_id().as_str() == "unprepared" {
                fixture.authorize(&turn, &attempt, intent, false);
                fixture.commit_outcome(&turn, &attempt, intent);
                continue;
            }
            fixture.authorize(&turn, &attempt, intent, true);
            fixture.prepare(&attempt, intent);
            fixture.start(&attempt, intent);
            let is_ninth = intent.tool_call_id().as_str() == "check-8";
            let content = if is_ninth {
                r#"{"conclusion":"failed","exit_code":19,"file_versions":["original"]}"#
            } else {
                r#"{"conclusion":"passed","exit_code":0}"#
            };
            fixture.outcome(
                &attempt,
                intent,
                if is_ninth {
                    EffectOutcome::Failed
                } else {
                    EffectOutcome::Applied
                },
                Some(record_result(content, ToolResultSensitivity::Workspace)),
            );
            fixture.commit_outcome(&turn, &attempt, intent);
            if intent.tool_call_id().as_str() == "check-7" {
                observed_eight = fixture.journal.last_event_sequence();
            }
        }
        let observed_nine = fixture.journal.last_event_sequence();
        assert!(matches!(
            fixture.read(&turn, &start, observed_eight, 8),
            Err(SqliteJournalError::CodingCheckRecordUnavailable { .. })
        ));
        for index in 0..9 {
            let record = fixture.read(&turn, &start, observed_nine, index).unwrap();
            assert_eq!(record.record_count, 9);
            assert_eq!(record.turn_id, turn);
            assert_eq!(record.attempt_id, attempt);
            assert_eq!(
                record.intent.tool_call_id().as_str(),
                format!("check-{index}")
            );
            assert_eq!(
                record.effect_id.as_str(),
                format!("builtin-effect:check-{index}")
            );
            let expected = if index == 8 {
                EffectOutcome::Failed
            } else {
                EffectOutcome::Applied
            };
            assert_eq!(record.phase, ToolEffectPhase::OutcomeRecorded(expected));
        }
        let ninth = fixture.read(&turn, &start, observed_nine, 8).unwrap();
        assert_eq!(
            &ninth.intent,
            intents
                .iter()
                .find(|intent| intent.tool_call_id().as_str() == "check-8")
                .unwrap()
        );
        assert_eq!(
            ninth.result.as_ref().unwrap().content().as_str(),
            r#"{"conclusion":"failed","exit_code":19,"file_versions":["original"]}"#
        );
        assert!(
            ninth
                .result
                .as_ref()
                .unwrap()
                .output_references()
                .is_empty()
        );
        assert!(matches!(
            fixture.read(&turn, &start, observed_nine, 9),
            Err(SqliteJournalError::CodingCheckRecordUnavailable { .. })
        ));

        // The next attempt may reuse a call and effect ID. Its known Cancelled
        // result is readable even before the canonical tool outcome is committed.
        let (next_attempt, next_intents) =
            fixture.start_attempt("next", &[("check-0", "verification.run")]);
        let next = &next_intents[0];
        fixture.authorize(&turn, &next_attempt, next, true);
        fixture.prepare(&next_attempt, next);
        fixture.start(&next_attempt, next);
        let cancelled = record_result(
            r#"{"termination":"cancelled"}"#,
            ToolResultSensitivity::Workspace,
        );
        let observed_ten = fixture.outcome(
            &next_attempt,
            next,
            EffectOutcome::Cancelled,
            Some(cancelled.clone()),
        );
        let tenth = fixture.read(&turn, &start, observed_ten, 9).unwrap();
        assert_eq!(tenth.attempt_id, next_attempt);
        assert_eq!(
            tenth.phase,
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Cancelled)
        );
        assert_eq!(tenth.result, Some(cancelled));
        assert_eq!(tenth.record_count, 10);
        fixture.commit_outcome(&turn, &next_attempt, next);
        fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());

        let (later_turn, later_start) = fixture.start_turn("later");
        let (later_attempt, later_intents) =
            fixture.start_attempt("later", &[("check-0", "verification.run")]);
        fixture.authorize(&later_turn, &later_attempt, &later_intents[0], true);
        fixture.prepare(&later_attempt, &later_intents[0]);
        fixture.start(&later_attempt, &later_intents[0]);
        fixture.outcome(
            &later_attempt,
            &later_intents[0],
            EffectOutcome::Applied,
            Some(record_result("{}", ToolResultSensitivity::Workspace)),
        );
        fixture.commit_outcome(&later_turn, &later_attempt, &later_intents[0]);
        fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());
        for index in 0..16 {
            fixture.start_turn(&format!("after-{index}"));
            fixture.apply(ReducerAction::FailTurn { reason: None }, Vec::new());
        }
        let later_end = fixture.journal.last_event_sequence();
        assert_eq!(
            fixture.read(&turn, &start, observed_nine, 8).unwrap(),
            ninth
        );
        assert_eq!(fixture.read(&turn, &start, later_end, 9).unwrap(), tenth);
        assert!(fixture.read(&turn, &start, later_end, 10).is_err());
        assert_eq!(
            fixture
                .read(&later_turn, &later_start, later_end, 0)
                .unwrap()
                .attempt_id,
            later_attempt
        );
        assert!(fixture.read(&turn, &later_start, later_end, 0).is_err());
    }

    #[test]
    fn coding_check_record_preserves_prepared_started_and_unknown_observations() {
        let mut fixture = RecordFixture::new();
        let (turn, start) = fixture.start_turn("pending");
        let (attempt, intents) = fixture.start_attempt(
            "pending",
            &[
                ("completed", "verification.run"),
                ("pending", "verification.run"),
            ],
        );
        let completed = &intents[0];
        fixture.authorize(&turn, &attempt, completed, true);
        fixture.prepare(&attempt, completed);
        fixture.start(&attempt, completed);
        fixture.outcome(
            &attempt,
            completed,
            EffectOutcome::Applied,
            Some(record_result("{}", ToolResultSensitivity::Workspace)),
        );
        fixture.commit_outcome(&turn, &attempt, completed);
        let intent = &intents[1];
        fixture.authorize(&turn, &attempt, intent, true);
        let prepared = fixture.prepare(&attempt, intent);
        let started = fixture.start(&attempt, intent);
        let unknown = fixture.outcome(&attempt, intent, EffectOutcome::OutcomeUnknown, None);
        for (end, expected) in [
            (prepared, ToolEffectPhase::Prepared),
            (started, ToolEffectPhase::Started),
            (
                unknown,
                ToolEffectPhase::OutcomeRecorded(EffectOutcome::OutcomeUnknown),
            ),
        ] {
            let record = fixture.read(&turn, &start, end, 1).unwrap();
            assert_eq!(record.record_count, 2);
            assert_eq!(record.phase, expected);
            assert_eq!(record.result, None);
            assert_eq!(
                &fixture.read(&turn, &start, end, 0).unwrap().effect_id,
                completed.effect().effect_id()
            );
        }
    }

    #[test]
    fn coding_check_record_rejects_sensitive_result_without_cas() {
        let mut fixture = RecordFixture::new();
        let (turn, start) = fixture.start_turn("sensitive");
        let (attempt, intents) =
            fixture.start_attempt("sensitive", &[("sensitive", "verification.run")]);
        let intent = &intents[0];
        fixture.authorize(&turn, &attempt, intent, true);
        fixture.prepare(&attempt, intent);
        fixture.start(&attempt, intent);
        let end = fixture.outcome(
            &attempt,
            intent,
            EffectOutcome::Failed,
            Some(record_result("{}", ToolResultSensitivity::Sensitive)),
        );
        assert!(matches!(
            fixture.read(&turn, &start, end, 0),
            Err(SqliteJournalError::ToolOutputSensitive)
        ));
    }
}
