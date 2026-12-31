use super::*;
use codepursuit_core::{ModelAttemptOutcome, ReducerEvent, ToolIntent};
use codepursuit_protocol::{
    AssistantItemId, CanonicalToolOutcome, EffectDisposition, EffectOutcome, EffectToolOutcome,
};

pub(super) const ATTEMPT_EFFECT_SQL: &str = "SELECT sequence, turn_id, payload_json
    FROM execution_events
    WHERE session_id = ?1
      AND json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL
      AND json_extract(payload_json, '$.payload.attempt_id') = ?2
    ORDER BY sequence";
const CHILD_START_SQL: &str = "SELECT sequence, turn_id, payload_json FROM execution_events
    WHERE session_id = ?1 AND command_id = ?2 ORDER BY ordinal LIMIT 1";
const CHILD_RANGE_SQL: &str = "SELECT turn_id, payload_json FROM execution_events
    WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence";

#[derive(Clone, PartialEq, Eq)]
pub struct ResearchInvocation {
    pub parent_session_id: SessionId,
    pub parent_turn_id: TurnId,
    pub intent: ToolIntent,
    pub result: ToolResult,
    pub background_task: Option<BackgroundResearchTask>,
}

impl fmt::Debug for ResearchInvocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResearchInvocation")
            .field("parent_session_id", &self.parent_session_id)
            .field("parent_turn_id", &self.parent_turn_id)
            .field("intent", &"<redacted>")
            .field("result", &"<redacted>")
            .field(
                "background_task",
                &self.background_task.as_ref().map(|task| &task.task_id),
            )
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResearchAnswerItem {
    pub item_id: AssistantItemId,
    pub text: String,
}

impl fmt::Debug for ResearchAnswerItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResearchAnswerItem")
            .field("item_id", &self.item_id)
            .field("text", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedTurnAnswer {
    pub descriptor: SessionDescriptor,
    pub final_attempt_id: ModelAttemptId,
    pub items: Vec<ResearchAnswerItem>,
}

fn invocation_unavailable(detail: impl Into<String>) -> SqliteJournalError {
    SqliteJournalError::ResearchInvocationUnavailable {
        detail: detail.into(),
    }
}

fn answer_unavailable(detail: impl Into<String>) -> SqliteJournalError {
    SqliteJournalError::CommittedTurnAnswerUnavailable {
        detail: detail.into(),
    }
}

pub(super) fn decode_research_event(payload: &str) -> Result<ReducerEvent, SqliteJournalError> {
    decode_event(payload).map_err(|error| SqliteJournalError::Codec {
        detail: error.to_string(),
    })
}

pub(super) struct AttemptEffect {
    pub intent_sequence: i64,
    pub effect_sequence: i64,
    pub parent_turn_id: TurnId,
    pub intent: ToolIntent,
    pub observed: EffectToolOutcome,
    pub committed: bool,
}

/// Match only one attempt's indexed events; consumers apply their own
/// operation, outcome, and commitment requirements.
pub(super) fn query_attempt_effect(
    connection: &Connection,
    session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    effect_id: &EffectId,
    max_event_sequence: Option<i64>,
    unavailable: impl Fn(&str) -> SqliteJournalError,
) -> Result<AttemptEffect, SqliteJournalError> {
    let mut intents = Vec::new();
    let mut effect = None;
    let mut committed = Vec::new();
    {
        let mut statement = connection.prepare(ATTEMPT_EFFECT_SQL).map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![session_id.as_str(), attempt_id.as_str()])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let sequence: i64 = row.get(0).map_err(map_sqlite)?;
            // The indexed query is sequence-ordered; later events must not
            // influence a child invocation's original observation.
            if max_event_sequence.is_some_and(|maximum| sequence > maximum) {
                break;
            }
            let turn: String = row.get(1).map_err(map_sqlite)?;
            let payload: String = row.get(2).map_err(map_sqlite)?;
            match decode_research_event(&payload)? {
                ReducerEvent::ToolIntentRecorded {
                    tool_call_id,
                    intent,
                    ..
                } if intent
                    .effects()
                    .iter()
                    .any(|planned| planned.effect_id() == effect_id) =>
                {
                    intents.push((sequence, turn, tool_call_id, intent));
                }
                ReducerEvent::ToolEffectOutcomeRecorded {
                    tool_call_id,
                    intent_digest,
                    effect_id: recorded_effect,
                    outcome,
                    result,
                    ..
                } if &recorded_effect == effect_id => {
                    if effect.is_some() {
                        return Err(unavailable("multiple outcomes use this attempt and effect"));
                    }
                    effect = Some((
                        sequence,
                        turn,
                        tool_call_id,
                        intent_digest,
                        EffectToolOutcome {
                            effect_id: recorded_effect,
                            outcome,
                            result,
                        },
                    ));
                }
                ReducerEvent::ToolOutcomeCommitted {
                    tool_call_id,
                    intent_digest,
                    outcome,
                    ..
                } => committed.push((sequence, turn, tool_call_id, intent_digest, outcome)),
                _ => {}
            }
        }
    }
    let (effect_sequence, turn, call, digest, observed) = effect.ok_or_else(|| {
        if max_event_sequence.is_some() {
            unavailable("no effect outcome exists within the original observed range")
        } else {
            unavailable(
                "no effect outcome exists for this attempt and effect in the current Session",
            )
        }
    })?;
    let (intent_sequence, intent) = intents
        .into_iter()
        .find(|(sequence, intent_turn, intent_call, intent)| {
            *sequence < effect_sequence
                && intent_turn == &turn
                && intent_call == &call
                && intent.tool_call_id() == &call
                && intent.digest() == &digest
        })
        .map(|(sequence, _, _, intent)| (sequence, intent))
        .ok_or_else(|| unavailable("effect has no matching canonical intent"))?;
    let committed = committed.iter().any(
        |(sequence, committed_turn, committed_call, committed_digest, outcome)| {
            *sequence > effect_sequence
                && committed_turn == &turn
                && committed_call == &call
                && committed_digest == &digest
                && match outcome {
                    CanonicalToolOutcome::Effect(value) => value == &observed,
                    CanonicalToolOutcome::Effects(values) => values.effects().iter().any(|value| {
                        matches!(value, EffectDisposition::Observed(value) if value == &observed)
                    }),
                    CanonicalToolOutcome::NotExecuted(_) => false,
                }
        },
    );
    Ok(AttemptEffect {
        intent_sequence,
        effect_sequence,
        parent_turn_id: TurnId::new(turn).map_err(|error| corrupt(error.to_string()))?,
        intent,
        observed,
        committed,
    })
}

impl ToolOutputStore {
    /// Read a committed research effect from this handle's own Session.
    pub fn read_research_invocation(
        &self,
        attempt_id: &ModelAttemptId,
        effect_id: &EffectId,
    ) -> Result<ResearchInvocation, SqliteJournalError> {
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
            |detail| SqliteJournalError::ResearchInvocationUnavailable {
                detail: detail.to_owned(),
            },
        )?;
        let AttemptEffect {
            parent_turn_id,
            intent,
            observed,
            committed,
            ..
        } = matched;
        if intent.normalized_operation() != "agent.research" {
            return Err(invocation_unavailable(
                "effect belongs to a different tool operation",
            ));
        }
        if !committed {
            return Err(invocation_unavailable(
                "research effect has no matching committed outcome",
            ));
        }
        if observed.outcome != EffectOutcome::Applied {
            return Err(invocation_unavailable(format!(
                "research effect ended as {:?}",
                observed.outcome
            )));
        }
        let result = observed
            .result
            .ok_or_else(|| invocation_unavailable("applied research effect has no result"))?;
        let arguments: serde_json::Value = serde_json::from_str(intent.normalized_arguments())
            .map_err(|error| {
                invocation_unavailable(format!("research intent arguments are invalid: {error}"))
            })?;
        let arguments = arguments.as_object().ok_or_else(|| {
            invocation_unavailable("research intent arguments are not a JSON object")
        })?;
        let background = match arguments.get("background") {
            None => false,
            Some(serde_json::Value::Bool(value)) => *value,
            Some(_) => {
                return Err(invocation_unavailable(
                    "research background flag is not a boolean",
                ));
            }
        };
        let background_task = if background {
            let task = query_research_task(&transaction, &self.session_id, attempt_id, effect_id)?
                .ok_or_else(|| invocation_unavailable("background research task is missing"))?;
            if task.turn_id != parent_turn_id.as_str()
                || task.tool_call_id != intent.tool_call_id().as_str()
                || task.intent_digest != intent.digest().as_str()
            {
                return Err(invocation_unavailable(
                    "background task does not match the original research invocation",
                ));
            }
            if task.state != BackgroundResearchTaskState::Completed {
                return Err(invocation_unavailable(format!(
                    "background research task is {:?}",
                    task.state
                )));
            }
            let value: serde_json::Value = serde_json::from_str(result.content().as_str())
                .map_err(|error| {
                    invocation_unavailable(format!("background launch result is invalid: {error}"))
                })?;
            if value.get("task_id").and_then(|value| value.as_str()) != Some(task.task_id.as_str())
                || value.get("session_id").and_then(|value| value.as_str())
                    != Some(task.child_session_id.as_str())
                || value.get("state").and_then(|value| value.as_str()) != Some("accepted")
            {
                return Err(invocation_unavailable(
                    "background launch result does not match the task",
                ));
            }
            Some(task)
        } else {
            None
        };
        transaction.commit().map_err(map_sqlite)?;
        Ok(ResearchInvocation {
            parent_session_id: self.session_id.clone(),
            parent_turn_id,
            intent,
            result,
            background_task,
        })
    }
}

fn query_research_task(
    connection: &Connection,
    session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    effect_id: &EffectId,
) -> Result<Option<BackgroundResearchTask>, SqliteJournalError> {
    let row = connection
        .query_row(
            "SELECT task_id, child_session_id, turn_id, attempt_id, tool_call_id, effect_id,
            intent_digest, objective, model, effort, state, terminal_json,
            created_at_milliseconds, updated_at_milliseconds
         FROM background_research_tasks
         WHERE session_id = ?1 AND attempt_id = ?2 AND effect_id = ?3",
            params![session_id.as_str(), attempt_id.as_str(), effect_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, i64>(13)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    row.map(|row| {
        Ok(BackgroundResearchTask {
            task_id: row.0,
            child_session_id: row.1,
            turn_id: row.2,
            attempt_id: row.3,
            tool_call_id: row.4,
            effect_id: row.5,
            intent_digest: row.6,
            objective: row.7,
            model: row.8,
            effort: row.9,
            state: BackgroundResearchTaskState::from_str(&row.10)?,
            terminal_json: row.11,
            created_at_milliseconds: row.12,
            updated_at_milliseconds: row.13,
        })
    })
    .transpose()
}

pub(super) fn open_research_database(path: &Path) -> Result<Connection, SqliteJournalError> {
    if !path.exists() {
        return Err(SqliteJournalError::DatabaseNotFound {
            path: path.to_path_buf(),
        });
    }
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(map_sqlite)?;
    configure_busy_timeout(&connection)?;
    Ok(connection)
}

pub(super) fn read_child_descriptor(
    connection: &Connection,
    child_session: &SessionId,
) -> Result<SessionDescriptor, SqliteJournalError> {
    let descriptor_json = connection
        .query_row(
            "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
            [child_session.as_str()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| SqliteJournalError::SessionNotFound {
            session_id: child_session.clone(),
        })?
        .ok_or(SqliteJournalError::SessionDescriptorMissing)?;
    decode_descriptor(&descriptor_json).map_err(|detail| SqliteJournalError::Codec { detail })
}

pub(super) fn read_child_start_sequence(
    connection: &Connection,
    child_session: &SessionId,
    start_command: &CommandId,
    expected_turn: &TurnId,
    unavailable: impl Fn(&str) -> SqliteJournalError,
) -> Result<i64, SqliteJournalError> {
    let start = connection
        .query_row(
            CHILD_START_SQL,
            params![child_session.as_str(), start_command.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| unavailable("original start command is missing"))?;
    if start.1 != expected_turn.as_str()
        || !matches!(decode_research_event(&start.2)?, ReducerEvent::TurnStarted { turn_id } if &turn_id == expected_turn)
    {
        return Err(unavailable(
            "start command does not start the expected Turn",
        ));
    }
    Ok(start.0)
}

/// Read the final accepted assistant items of one committed child Turn.
pub fn read_committed_turn_answer(
    child_db: impl AsRef<Path>,
    child_session: &SessionId,
    start_command: &CommandId,
    expected_turn: &TurnId,
) -> Result<CommittedTurnAnswer, SqliteJournalError> {
    let mut connection = open_research_database(child_db.as_ref())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&transaction)?;
    let descriptor = read_child_descriptor(&transaction, child_session)?;
    let start = read_child_start_sequence(
        &transaction,
        child_session,
        start_command,
        expected_turn,
        |detail| SqliteJournalError::CommittedTurnAnswerUnavailable {
            detail: detail.to_owned(),
        },
    )?;
    let mut final_attempt_id: Option<ModelAttemptId> = None;
    let mut final_completed = false;
    let mut items = Vec::new();
    let mut committed = false;
    {
        let mut statement = transaction.prepare(CHILD_RANGE_SQL).map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![child_session.as_str(), start])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let turn: String = row.get(0).map_err(map_sqlite)?;
            if turn != expected_turn.as_str() {
                return Err(answer_unavailable(
                    "another Turn begins before the original Turn is committed",
                ));
            }
            let payload: String = row.get(1).map_err(map_sqlite)?;
            match decode_research_event(&payload)? {
                ReducerEvent::ModelAttemptStarted { attempt_id } => {
                    final_attempt_id = Some(attempt_id);
                    final_completed = false;
                    items.clear();
                }
                ReducerEvent::AssistantItemCommitted { attempt_id, item }
                    if final_attempt_id.as_ref() == Some(&attempt_id) =>
                {
                    if !item.text().trim().is_empty() {
                        items.push(ResearchAnswerItem {
                            item_id: item.assistant_item_id().clone(),
                            text: item.text().to_owned(),
                        });
                    }
                }
                ReducerEvent::ModelAttemptTerminalRecorded {
                    attempt_id,
                    outcome,
                } if final_attempt_id.as_ref() == Some(&attempt_id) => {
                    final_completed = outcome == ModelAttemptOutcome::Completed;
                }
                ReducerEvent::TurnCommitted => {
                    committed = true;
                    break;
                }
                ReducerEvent::TurnInterrupted
                | ReducerEvent::TurnFailed { .. }
                | ReducerEvent::RecoveryRequired => {
                    return Err(answer_unavailable("original Turn did not commit"));
                }
                _ => {}
            }
        }
    }
    if !committed {
        return Err(answer_unavailable(
            "original Turn has no committed terminal",
        ));
    }
    if !final_completed {
        return Err(answer_unavailable(
            "original Turn has no completed final attempt",
        ));
    }
    let final_attempt_id =
        final_attempt_id.ok_or_else(|| answer_unavailable("original Turn has no final attempt"))?;
    transaction.commit().map_err(map_sqlite)?;
    Ok(CommittedTurnAnswer {
        descriptor,
        final_attempt_id,
        items,
    })
}
