use super::*;
use codepursuit_core::{ProviderTerminal, ReducerEvent};
use codepursuit_protocol::AssistantItemId;

pub const MIN_PROVIDER_OUTPUT_READ_BYTES: u32 = 4;
pub const MAX_PROVIDER_OUTPUT_READ_BYTES: u32 = 8 * 1024;

const PROVIDER_OUTPUT_ATTEMPT_SQL: &str = "SELECT sequence, turn_id, command_id, payload_json
    FROM execution_events
    WHERE session_id = ?1
      AND json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL
      AND json_extract(payload_json, '$.payload.attempt_id') = ?2
      AND sequence <= ?3
      AND json_extract(payload_json, '$.kind') IN (
          'ProviderOutputObserved', 'ProviderTerminalDetailRecorded'
      )
    ORDER BY sequence";

/// The retained public text and its original provider attempt.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderOutputRecord {
    pub source_session_id: SessionId,
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub assistant_item_id: AssistantItemId,
    pub terminal: ProviderTerminal,
    pub observed_bytes: u64,
    pub retained_bytes: u64,
    pub truncated: bool,
    pub text: String,
}

impl fmt::Debug for ProviderOutputRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderOutputRecord")
            .field("source_session_id", &self.source_session_id)
            .field("turn_id", &self.turn_id)
            .field("attempt_id", &self.attempt_id)
            .field("assistant_item_id", &self.assistant_item_id)
            .field("terminal", &self.terminal)
            .field("observed_bytes", &self.observed_bytes)
            .field("retained_bytes", &self.retained_bytes)
            .field("truncated", &self.truncated)
            .field("text", &"<redacted>")
            .finish()
    }
}

/// A UTF-8 window into an original provider observation.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderOutputPage {
    pub source_session_id: SessionId,
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub assistant_item_id: AssistantItemId,
    pub terminal: ProviderTerminal,
    pub observed_bytes: u64,
    pub retained_bytes: u64,
    pub truncated: bool,
    pub text: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
}

impl fmt::Debug for ProviderOutputPage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderOutputPage")
            .field("source_session_id", &self.source_session_id)
            .field("turn_id", &self.turn_id)
            .field("attempt_id", &self.attempt_id)
            .field("assistant_item_id", &self.assistant_item_id)
            .field("terminal", &self.terminal)
            .field("observed_bytes", &self.observed_bytes)
            .field("retained_bytes", &self.retained_bytes)
            .field("truncated", &self.truncated)
            .field("offset", &self.offset)
            .field("next_offset", &self.next_offset)
            .field("text", &"<redacted>")
            .finish()
    }
}

impl ToolOutputStore {
    /// Read a complete retained item from the original attempt and terminal.
    pub fn provider_output_record(
        &self,
        attempt_id: &ModelAttemptId,
        assistant_item_id: &AssistantItemId,
    ) -> Result<ProviderOutputRecord, SqliteJournalError> {
        let mut connection =
            Connection::open_with_flags(&self.database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        let session_exists = transaction
            .query_row(
                "SELECT 1 FROM runtime_sessions WHERE session_id = ?1",
                [self.session_id.as_str()],
                |_| Ok(()),
            )
            .optional()
            .map_err(map_sqlite)?
            .is_some();
        if !session_exists {
            return Err(provider_output_unavailable(
                "requesting Session no longer exists",
            ));
        }

        let mut record = query_provider_output(
            &transaction,
            &self.session_id,
            attempt_id,
            assistant_item_id,
            i64::MAX,
        )?;
        for (session_id, sequence) in &self.ancestor_event_sequences {
            if record.is_some() {
                break;
            }
            record = query_provider_output(
                &transaction,
                session_id,
                attempt_id,
                assistant_item_id,
                to_sqlite_u64(sequence.0, "provider output ancestor sequence")?,
            )?;
        }
        let record = record.ok_or_else(|| {
            provider_output_unavailable("no retained item matches this attempt and item in the current Session or inherited history")
        })?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(record)
    }

    /// Read a page from a retained observation in this Session's history.
    pub fn read_provider_output(
        &self,
        attempt_id: &ModelAttemptId,
        assistant_item_id: &AssistantItemId,
        offset: u64,
        max_bytes: u32,
    ) -> Result<ProviderOutputPage, SqliteJournalError> {
        if !(MIN_PROVIDER_OUTPUT_READ_BYTES..=MAX_PROVIDER_OUTPUT_READ_BYTES).contains(&max_bytes) {
            return Err(SqliteJournalError::ProviderOutputPageSizeInvalid {
                requested: max_bytes,
            });
        }
        let record = self.provider_output_record(attempt_id, assistant_item_id)?;
        if offset > record.retained_bytes {
            return Err(SqliteJournalError::ProviderOutputRangeOutOfBounds {
                offset,
                size_bytes: record.retained_bytes,
            });
        }
        let start = usize::try_from(offset).map_err(|_| SqliteJournalError::NumericOutOfRange {
            field: "provider output offset",
        })?;
        if !record.text.is_char_boundary(start) {
            return Err(SqliteJournalError::ProviderOutputInvalidByteOffset { offset });
        }
        let mut end = start
            .saturating_add(max_bytes as usize)
            .min(record.text.len());
        while !record.text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(ProviderOutputPage {
            source_session_id: record.source_session_id,
            turn_id: record.turn_id,
            attempt_id: record.attempt_id,
            assistant_item_id: record.assistant_item_id,
            terminal: record.terminal,
            observed_bytes: record.observed_bytes,
            retained_bytes: record.retained_bytes,
            truncated: record.truncated,
            text: record.text[start..end].to_owned(),
            offset,
            next_offset: (end < record.text.len()).then_some(end as u64),
        })
    }
}

fn provider_output_unavailable(detail: &str) -> SqliteJournalError {
    SqliteJournalError::ProviderOutputUnavailable {
        detail: detail.to_owned(),
    }
}

fn query_provider_output(
    connection: &Connection,
    session_id: &SessionId,
    attempt_id: &ModelAttemptId,
    assistant_item_id: &AssistantItemId,
    maximum_sequence: i64,
) -> Result<Option<ProviderOutputRecord>, SqliteJournalError> {
    let mut statement = connection
        .prepare(PROVIDER_OUTPUT_ATTEMPT_SQL)
        .map_err(map_sqlite)?;
    let mut rows = statement
        .query(params![
            session_id.as_str(),
            attempt_id.as_str(),
            maximum_sequence
        ])
        .map_err(map_sqlite)?;
    let mut observed = None;
    let mut terminal = None;
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let turn: String = row.get(1).map_err(map_sqlite)?;
        let command: String = row.get(2).map_err(map_sqlite)?;
        let payload: String = row.get(3).map_err(map_sqlite)?;
        let event = decode_event(&payload).map_err(|error| SqliteJournalError::Codec {
            detail: error.to_string(),
        })?;
        match event {
            ReducerEvent::ProviderOutputObserved { observation, .. } => {
                if let Some(item) = observation
                    .items()
                    .iter()
                    .find(|item| item.assistant_item_id() == assistant_item_id)
                {
                    observed = Some((turn, command, item.clone()));
                }
            }
            ReducerEvent::ProviderTerminalDetailRecorded {
                terminal: value, ..
            } => {
                terminal = Some((turn, command, value));
            }
            _ => unreachable!("query selects only provider observation and terminal events"),
        }
    }
    let Some((turn, command, item)) = observed else {
        return Ok(None);
    };
    let terminal = match terminal {
        Some((terminal_turn, terminal_command, value))
            if terminal_turn == turn && terminal_command == command =>
        {
            value
        }
        _ => {
            return Err(provider_output_unavailable(
                "original observation has no matching terminal",
            ));
        }
    };
    Ok(Some(ProviderOutputRecord {
        source_session_id: session_id.clone(),
        turn_id: TurnId::new(turn).map_err(|error| corrupt(error.to_string()))?,
        attempt_id: attempt_id.clone(),
        assistant_item_id: item.assistant_item_id().clone(),
        terminal,
        observed_bytes: item.observed_bytes() as u64,
        retained_bytes: item.retained_bytes() as u64,
        truncated: item.truncated(),
        text: item.text().to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_output_attempt_query_uses_existing_index() {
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
        let sql = format!("EXPLAIN QUERY PLAN {PROVIDER_OUTPUT_ATTEMPT_SQL}");
        let mut statement = connection.prepare(&sql).unwrap();
        let plan: Vec<String> = statement
            .query_map(params!["session", "attempt", 123], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let plan = plan.join("; ");
        assert!(plan.contains("execution_events_by_attempt"), "{plan}");
        assert!(plan.contains("<expr>=?"), "{plan}");
        assert!(
            !plan.contains("SCAN") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }
}
