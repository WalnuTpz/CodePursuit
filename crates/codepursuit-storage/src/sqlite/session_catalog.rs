use super::{
    Connection, OpenFlags, OptionalExtension, SessionCatalogEntry, SessionFirstRequestPreview,
    SessionId, SqliteJournalError, configure_busy_timeout, decode_session_catalog_row, map_sqlite,
    params, read_first_request_preview, read_session_catalog_row, validate_database_contract,
};
use std::cell::OnceCell;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionProgress {
    pub(super) latest_input: Option<String>,
    pub(super) last_event: Option<String>,
    pub(super) local_outcome: Option<String>,
    pub(super) has_draft: bool,
    pub(super) queued: usize,
    pub(super) recovered: usize,
}

// Sorting by both revision and ordinal can force SQLite to find a second
// matching revision before returning the first. Resolve ties inside one command.
// Skip automatic Goal inputs. Keep drafts and queued text out of the results.
const LATEST_INPUT: &str =
    "SELECT substr(json_extract(ledger.payload_json, '$.payload.input'), 1, ?2),
        json_extract(ledger.payload_json, '$.payload.turn_id'), command.next_revision
    FROM runtime_commands AS command
    CROSS JOIN semantic_ledger AS ledger
      ON ledger.session_id = command.session_id AND ledger.command_id = command.command_id
    WHERE command.session_id = ?1 AND command.ledger_count > 0
      AND json_extract(ledger.payload_json, '$.kind') = 'UserInputAccepted'
      AND coalesce(json_extract(ledger.payload_json, '$.payload.source'), 'user') = 'user'
      AND NOT EXISTS (
          SELECT 1 FROM semantic_ledger AS later
          WHERE later.session_id = ledger.session_id AND later.command_id = ledger.command_id
            AND later.ordinal > ledger.ordinal
            AND json_extract(later.payload_json, '$.kind') = 'UserInputAccepted'
            AND coalesce(json_extract(later.payload_json, '$.payload.source'), 'user') = 'user')
    ORDER BY command.next_revision DESC LIMIT 1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionResumePreview {
    pub first: SessionFirstRequestPreview,
    pub latest: Option<String>,
    pub reply: Option<String>,
    pub check: Option<SessionCheckPreview>,
}

fn excerpt(mut text: String, limit: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(limit) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// The most recent local verification intent. A missing conclusion includes
/// interrupted, denied and pending checks. Background state is recorded separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCheckPreview {
    pub command: String,
    pub conclusion: Option<String>,
    pub background_state: Option<String>,
    pub background_exit_code: Option<i64>,
}

// Locate the latest builtin check on demand. Match its own attempt and digest,
// never an unrelated tool that happens to return a "conclusion" field.
fn last_check(
    connection: &Connection,
    id: &str,
) -> Result<Option<SessionCheckPreview>, SqliteJournalError> {
    connection.query_row(
        "WITH latest AS MATERIALIZED (
             SELECT json_extract(payload_json, '$.payload.attempt_id') AS attempt,
                    json_extract(payload_json, '$.payload.intent.digest') AS digest,
                    json_extract(payload_json, '$.payload.intent.effects[0].effect_id') AS effect,
                    json_extract(payload_json, '$.payload.intent.normalized_arguments') AS args
             FROM execution_events
             WHERE session_id = ?1
               AND json_extract(payload_json, '$.kind') = 'ToolIntentRecorded'
               AND json_extract(payload_json, '$.payload.intent.principal.kind') = 'Builtin'
               AND json_extract(payload_json, '$.payload.intent.principal.id') = ?2
               AND json_extract(payload_json, '$.payload.intent.normalized_operation') = 'verification.run'
             ORDER BY sequence DESC LIMIT 1
         )
         SELECT substr((SELECT group_concat(value, ' ') FROM json_each(args, '$.argv')), 1, 241),
                CASE WHEN task.state IS NULL
                          AND json_extract(result.payload_json, '$.payload.result.sensitivity') IN ('Public', 'Workspace')
                          AND json_extract(result.payload_json, '$.payload.result.content.kind') = 'Json'
                     THEN json_extract(json_extract(result.payload_json, '$.payload.result.content.value'), '$.conclusion')
                END,
                task.state, json_extract(result.payload_json, '$.payload.outcome'),
                CASE WHEN task.state = 'exited' AND json_valid(task.terminal_json)
                     THEN task.terminal_json -> '$.exit_code' END
         FROM latest
         LEFT JOIN execution_events AS result ON result.session_id = ?1
           AND json_extract(result.payload_json, '$.payload.attempt_id') IS NOT NULL
           AND json_extract(result.payload_json, '$.payload.attempt_id') = latest.attempt
           AND json_extract(result.payload_json, '$.payload.intent_digest') = latest.digest
           AND json_extract(result.payload_json, '$.payload.effect_id') = latest.effect
           AND json_extract(result.payload_json, '$.kind') = 'ToolEffectOutcomeRecorded'
         LEFT JOIN background_process_tasks AS task ON task.session_id = ?1
           AND task.attempt_id = latest.attempt AND task.effect_id = latest.effect
           AND task.intent_digest = latest.digest",
        params![id, codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1],
        |row| {
            // As in /changes, an explicit null is a confirmed exit without a
            // numeric status. Missing details cannot establish a result.
            let launch: Option<String> = row.get(3)?;
            let exit: Option<String> = row.get(4)?;
            let background_exit_code = exit.as_deref().and_then(|code| code.parse().ok());
            let conclusion = match (launch.as_deref(), background_exit_code, exit.as_deref()) {
                (Some("Applied"), Some(0), _) => Some("passed".to_owned()),
                (Some("Applied"), Some(_), _) | (Some("Applied"), None, Some("null")) => {
                    Some("failed".to_owned())
                }
                _ => row.get(1)?,
            };
            Ok(SessionCheckPreview {
                command: excerpt(row.get(0)?, 240),
                conclusion,
                background_state: row.get(2)?,
                background_exit_code,
            })
        },
    ).optional().map_err(map_sqlite)
}

/// A position in the activity-descending, Session-ID-ascending catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogCursor {
    last_activity_milliseconds: Option<i64>,
    session_id: SessionId,
}

impl SessionCatalogCursor {
    pub fn from_entry(entry: &SessionCatalogEntry) -> Self {
        Self {
            last_activity_milliseconds: entry.last_activity_milliseconds(),
            session_id: entry.session_id().clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCatalogDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogPage {
    pub entries: Vec<SessionCatalogEntry>,
    pub has_more: bool,
}

/// The read transaction fixes both the activity order and all row contents.
/// Only keys are sorted up front. Fetch previews when their page is visited.
pub struct SessionCatalogReader {
    connection: Connection,
    order: OnceCell<Vec<CatalogSlot>>,
}

struct CatalogSlot {
    activity: Option<i64>,
    id: String,
    entry: OnceCell<Box<SessionCatalogEntry>>,
}

// Bound retained previews even if the user searches through a very large
// history. Older candidates still participate in every search.
const RETAINED_ENTRIES: usize = 16_384;

const ACTIVITY_ORDER: &str = "SELECT sessions.session_id, last_event.timestamp_milliseconds
    FROM runtime_sessions AS sessions
    LEFT JOIN runtime_projection AS projection ON projection.session_id = sessions.session_id
    LEFT JOIN execution_events AS last_event
      ON last_event.session_id = sessions.session_id
     AND last_event.sequence = projection.last_event_sequence
     AND projection.last_event_sequence > 0
    ORDER BY last_event.timestamp_milliseconds DESC, sessions.session_id ASC";

// Drive the indexed lookups from the requested IDs. Keep the two ledger
// probes in revision order so each can stop at its first matching input.
const ENTRY_SELECT: &str = "SELECT sessions.session_id, projection.revision,
        projection.last_event_sequence, sessions.parent_session_id, sessions.parent_checkpoint_id,
        sessions.descriptor_json, last_event.timestamp_milliseconds,
        (SELECT substr(json_extract(ledger.payload_json, '$.payload.input'), 1, 240)
         FROM runtime_commands AS command
         CROSS JOIN semantic_ledger AS ledger
           ON ledger.session_id = command.session_id AND ledger.command_id = command.command_id
         WHERE command.session_id = sessions.session_id
           AND json_extract(ledger.payload_json, '$.kind') = 'UserInputAccepted'
           AND NOT EXISTS (
               SELECT 1 FROM semantic_ledger AS earlier
               WHERE earlier.session_id = ledger.session_id AND earlier.command_id = ledger.command_id
                 AND earlier.ordinal < ledger.ordinal
                 AND json_extract(earlier.payload_json, '$.kind') = 'UserInputAccepted')
         ORDER BY command.next_revision LIMIT 1),
        sessions.name,
        (SELECT substr(json_extract(ledger.payload_json, '$.payload.input'), 1, 240)
         FROM runtime_commands AS command
         CROSS JOIN semantic_ledger AS ledger
           ON ledger.session_id = command.session_id AND ledger.command_id = command.command_id
         WHERE command.session_id = sessions.session_id AND command.ledger_count > 0
           AND json_extract(ledger.payload_json, '$.kind') = 'UserInputAccepted'
           AND coalesce(json_extract(ledger.payload_json, '$.payload.source'), 'user') = 'user'
           AND NOT EXISTS (
               SELECT 1 FROM semantic_ledger AS later
               WHERE later.session_id = ledger.session_id AND later.command_id = ledger.command_id
                 AND later.ordinal > ledger.ordinal
                 AND json_extract(later.payload_json, '$.kind') = 'UserInputAccepted'
                 AND coalesce(json_extract(later.payload_json, '$.payload.source'), 'user') = 'user')
         ORDER BY command.next_revision DESC LIMIT 1),
        json_extract(last_event.payload_json, '$.kind'),
        CASE json_extract(last_event.payload_json, '$.kind')
            WHEN 'ReviewOutcomeCommitted' THEN json_extract(last_event.payload_json, '$.payload.review.outcome')
            WHEN 'LocalShellOutcomeCommitted' THEN json_extract(last_event.payload_json, '$.payload.shell.outcome')
        END,
        EXISTS (SELECT 1 FROM session_input_drafts WHERE session_id = sessions.session_id
                AND (input != '' OR attachments_json != '[]')),
        (SELECT count(*) FROM follow_up_queue WHERE session_id = sessions.session_id),
        (SELECT count(*) FROM recovered_inputs WHERE session_id = sessions.session_id)";

const ENTRY_JOINS: &str = "LEFT JOIN runtime_projection AS projection
      ON projection.session_id = sessions.session_id
    LEFT JOIN execution_events AS last_event
      ON last_event.session_id = sessions.session_id
     AND last_event.sequence = projection.last_event_sequence
     AND projection.last_event_sequence > 0";

pub(super) fn read_entries(
    connection: &Connection,
    ids: Option<&[&str]>,
) -> Result<Vec<SessionCatalogEntry>, SqliteJournalError> {
    let (source, order) = if ids.is_some() {
        (
            "json_each(?1) AS requested CROSS JOIN runtime_sessions AS sessions ON sessions.session_id = requested.value",
            "requested.key",
        )
    } else {
        ("runtime_sessions AS sessions", "sessions.session_id")
    };
    let sql = format!("{ENTRY_SELECT} FROM {source} {ENTRY_JOINS} ORDER BY {order}");
    let parameter =
        ids.map(|ids| serde_json::to_string(ids).expect("Session IDs serialize as strings"));
    let mut statement = connection.prepare(&sql).map_err(map_sqlite)?;
    statement
        .query_map(
            rusqlite::params_from_iter(parameter),
            read_session_catalog_row,
        )
        .map_err(map_sqlite)?
        .map(|row| decode_session_catalog_row(row.map_err(map_sqlite)?))
        .collect()
}

impl SessionCatalogReader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SqliteJournalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(SqliteJournalError::DatabaseNotFound {
                path: path.to_path_buf(),
            });
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sqlite)?;
        configure_busy_timeout(&connection)?;
        connection
            .execute_batch("BEGIN DEFERRED")
            .map_err(map_sqlite)?;
        // Contract reads occur inside the transaction, fixing the snapshot
        // before the caller can issue the first catalog request.
        validate_database_contract(&connection)?;
        Ok(Self {
            connection,
            order: OnceCell::new(),
        })
    }

    /// Return a page in traversal order, exclusive of `after`.
    pub fn page(
        &self,
        after: Option<&SessionCatalogCursor>,
        direction: SessionCatalogDirection,
        limit: usize,
    ) -> Result<SessionCatalogPage, SqliteJournalError> {
        let slots = self.slots()?;
        let backward = direction == SessionCatalogDirection::Backward;
        let edge = match after {
            None if backward => slots.len(),
            None => 0,
            Some(cursor) => slots.partition_point(|slot| {
                let order = cursor
                    .last_activity_milliseconds
                    .cmp(&slot.activity)
                    .then_with(|| slot.id.as_str().cmp(cursor.session_id.as_str()));
                order.is_lt() || (!backward && order.is_eq())
            }),
        };
        self.page_from(slots, edge, backward, limit)
    }

    /// Return a page in traversal order from an activity group, including that
    /// group only when `inclusive` is true. From a non-NULL edge, forward
    /// includes older groups and NULL; backward includes newer groups.
    /// `None` denotes the NULL group: forward is either NULL or empty, while
    /// backward is either all groups or only the non-NULL groups.
    pub fn page_at_activity_edge(
        &self,
        activity: Option<i64>,
        inclusive: bool,
        direction: SessionCatalogDirection,
        limit: usize,
    ) -> Result<SessionCatalogPage, SqliteJournalError> {
        let slots = self.slots()?;
        let backward = direction == SessionCatalogDirection::Backward;
        let edge = slots.partition_point(|slot| {
            slot.activity > activity || (slot.activity == activity && inclusive == backward)
        });
        self.page_from(slots, edge, backward, limit)
    }

    fn slots(&self) -> Result<&[CatalogSlot], SqliteJournalError> {
        if let Some(slots) = self.order.get() {
            return Ok(slots);
        }
        let mut statement = self
            .connection
            .prepare(ACTIVITY_ORDER)
            .map_err(map_sqlite)?;
        let slots = statement
            .query_map([], |row| {
                Ok(CatalogSlot {
                    activity: row.get(1)?,
                    id: row.get(0)?,
                    entry: OnceCell::new(),
                })
            })
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        Ok(self.order.get_or_init(|| slots))
    }

    fn page_from(
        &self,
        slots: &[CatalogSlot],
        edge: usize,
        backward: bool,
        limit: usize,
    ) -> Result<SessionCatalogPage, SqliteJournalError> {
        let (start, end, has_more) = if backward {
            (edge.saturating_sub(limit), edge, edge > limit)
        } else {
            (
                edge,
                edge.saturating_add(limit).min(slots.len()),
                slots.len() - edge > limit,
            )
        };
        let page = &slots[start..end];
        let missing = page
            .iter()
            .filter(|slot| slot.entry.get().is_none())
            .map(|slot| slot.id.as_str())
            .collect::<Vec<_>>();
        let mut fetched = if missing.is_empty() {
            Vec::new()
        } else {
            read_entries(&self.connection, Some(&missing))?
        }
        .into_iter();
        let mut entries = Vec::with_capacity(page.len());
        for (offset, slot) in page.iter().enumerate() {
            if let Some(entry) = slot.entry.get() {
                entries.push(entry.as_ref().clone());
            } else {
                let entry = fetched
                    .next()
                    .expect("each key belongs to the same read snapshot");
                if start + offset < RETAINED_ENTRIES {
                    slot.entry.get_or_init(|| Box::new(entry.clone()));
                }
                entries.push(entry);
            }
        }
        if backward {
            entries.reverse();
        }
        Ok(SessionCatalogPage { entries, has_more })
    }

    pub fn lookup(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionCatalogEntry>, SqliteJournalError> {
        Ok(read_entries(&self.connection, Some(&[session_id.as_str()]))?.pop())
    }

    pub fn preview(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionFirstRequestPreview>, SqliteJournalError> {
        read_first_request_preview(&self.connection, session_id)
    }

    /// Read only the selected Session from the same snapshot as its list row.
    pub fn resume_preview(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionResumePreview>, SqliteJournalError> {
        let Some(first) = self.preview(session_id)? else {
            return Ok(None);
        };
        let id = session_id.as_str();
        let latest = self
            .connection
            .query_row(LATEST_INPUT, params![id, 2049], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .optional()
            .map_err(map_sqlite)?;
        let mut preview = SessionResumePreview {
            first,
            latest: None,
            reply: None,
            check: last_check(&self.connection, id)?,
        };
        if let Some((input, turn, revision)) = latest {
            preview.latest = Some(excerpt(input, 2048));
            // A failed follow-up must never borrow the previous turn's answer.
            preview.reply = self.connection.query_row(
                "SELECT substr(json_extract(ledger.payload_json, '$.payload.text'), 1, 2049)
                 FROM runtime_commands AS command
                 CROSS JOIN semantic_ledger AS ledger
                   ON ledger.session_id = command.session_id AND ledger.command_id = command.command_id
                 WHERE command.session_id = ?1 AND command.next_revision >= ?2
                   AND command.ledger_count > 0
                   AND json_extract(ledger.payload_json, '$.kind') = 'FinalAssistantItemCommitted'
                   AND json_extract(ledger.payload_json, '$.payload.turn_id') = ?3
                 ORDER BY command.next_revision DESC, ledger.ordinal DESC LIMIT 1",
                params![id, revision, turn],
                |row| row.get(0),
            ).optional().map_err(map_sqlite)?.map(|text| excerpt(text, 2048));
        }
        Ok(Some(preview))
    }

    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.connection.get_interrupt_handle()
    }
}
