mod integration;

pub use integration::CodingIntegrationPoint;

use super::*;
use rusqlite::{Row, Transaction};

pub const MAX_BACKGROUND_CODING_TASKS: usize = 2;

#[cfg(test)]
mod role_source_tests {
    use super::*;

    #[test]
    fn task_intent_query_uses_the_original_attempt_index() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("role.db");
        let session = SessionId::new("role-source").unwrap();
        let journal = SqliteRuntimeJournal::create(&path, session.clone()).unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            super::super::research_result::ATTEMPT_EFFECT_SQL
        );
        let mut statement = journal.connection.prepare(&sql).unwrap();
        let plan = statement
            .query_map(params![session.as_str(), "attempt"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(plan.contains("execution_events_by_attempt"), "{plan}");
        assert!(plan.contains("<expr>=?"), "{plan}");
        assert!(
            !plan.contains("SCAN") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }

    #[test]
    fn latest_task_looks_up_dispatches_by_attempt_for_one_child() {
        let directory = tempfile::TempDir::new().unwrap();
        let journal = SqliteRuntimeJournal::create(
            directory.path().join("latest.db"),
            SessionId::new("parent").unwrap(),
        )
        .unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {}", latest_task_sql());
        let mut statement = journal.connection.prepare(&sql).unwrap();
        let plan = statement
            .query_map(["parent", "child"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(
            plan.contains("session_id=? AND child_session_id=?"),
            "{plan}"
        );
        assert!(
            plan.contains("execution_events_by_attempt (session_id=? AND <expr>=?)"),
            "{plan}"
        );
    }
}

const ROOTS_SQL: &str = r#"CREATE TABLE background_coding_roots (
    session_id TEXT NOT NULL,
    child_session_id TEXT NOT NULL,
    root_owner_task_id TEXT NOT NULL,
    base_commit TEXT NOT NULL,
    object_format TEXT NOT NULL CHECK(object_format IN ('sha1', 'sha256')),
    materialization_policy_json TEXT NOT NULL
        CHECK(length(CAST(materialization_policy_json AS BLOB)) <= 8192),
    owner_container_path TEXT NOT NULL,
    owner_container_identity_json TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    root_identity_json TEXT NOT NULL,
    setup_phase TEXT NOT NULL CHECK(setup_phase IN (
        'allocated', 'prepared', 'published', 'child_bound'
    )),
    lifetime TEXT NOT NULL CHECK(lifetime IN (
        'preparing', 'retained', 'release_pending', 'released', 'outcome_unknown'
    )),
    created_at_milliseconds INTEGER NOT NULL,
    updated_at_milliseconds INTEGER NOT NULL,
    PRIMARY KEY(session_id, child_session_id),
    UNIQUE(session_id, root_owner_task_id),
    FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id),
    FOREIGN KEY(session_id, root_owner_task_id)
        REFERENCES background_coding_tasks(session_id, task_id)
        DEFERRABLE INITIALLY DEFERRED
) STRICT"#;

const TASKS_SQL: &str = r#"CREATE TABLE background_coding_tasks (
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    child_session_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    tool_call_id TEXT NOT NULL,
    effect_id TEXT NOT NULL,
    intent_digest TEXT NOT NULL,
    task TEXT NOT NULL CHECK(length(CAST(task AS BLOB)) BETWEEN 1 AND 8192),
    acceptance TEXT NOT NULL
        CHECK(length(CAST(acceptance AS BLOB)) BETWEEN 1 AND 8192),
    model TEXT NOT NULL CHECK(length(model) > 0),
    effort TEXT,
    child_turn_id TEXT NOT NULL,
    start_command_id TEXT NOT NULL,
    start_sequence INTEGER CHECK(start_sequence IS NULL OR start_sequence >= 0),
    observed_end_sequence INTEGER
        CHECK(observed_end_sequence IS NULL OR observed_end_sequence >= 0),
    state TEXT NOT NULL CHECK(state IN (
        'preparing', 'running', 'stop_requested', 'completed', 'cancelled',
        'timed_out', 'failed', 'outcome_unknown'
    )),
    terminal_json TEXT
        CHECK(terminal_json IS NULL OR length(CAST(terminal_json AS BLOB)) <= 65536),
    admitted_at_milliseconds INTEGER NOT NULL,
    deadline_at_milliseconds INTEGER NOT NULL,
    updated_at_milliseconds INTEGER NOT NULL,
    parent_acknowledged_at_milliseconds INTEGER
        CHECK(parent_acknowledged_at_milliseconds IS NULL OR
              (state = 'outcome_unknown' AND parent_acknowledged_at_milliseconds >= 0)),
    PRIMARY KEY(session_id, task_id),
    UNIQUE(session_id, attempt_id, effect_id),
    FOREIGN KEY(session_id) REFERENCES runtime_sessions(session_id),
    FOREIGN KEY(session_id, child_session_id)
        REFERENCES background_coding_roots(session_id, child_session_id),
    CHECK(observed_end_sequence IS NULL OR
          (start_sequence IS NOT NULL AND observed_end_sequence >= start_sequence))
) STRICT"#;

const UNSETTLED_INDEX_SQL: &str = "CREATE UNIQUE INDEX background_coding_tasks_one_unsettled_child ON background_coding_tasks(session_id, child_session_id) WHERE state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')";
const CHILD_INDEX_SQL: &str = "CREATE INDEX background_coding_tasks_child ON background_coding_tasks(session_id, child_session_id, state)";
const PENDING_ROOT_INDEX_SQL: &str = "CREATE INDEX background_coding_roots_pending ON background_coding_roots(session_id, lifetime) WHERE lifetime IN ('release_pending', 'outcome_unknown')";

// Match the partial predicate so both lookups avoid scanning retained task history.
const UNKNOWN_TASK_SQL: &str = "SELECT task_id FROM background_coding_tasks
 INDEXED BY background_coding_tasks_one_unsettled_child
 WHERE session_id = ?1
   AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')
   AND state = 'outcome_unknown' AND parent_acknowledged_at_milliseconds IS NULL
 LIMIT 1";
const UNSETTLED_COUNT_SQL: &str = "SELECT count(*) FROM background_coding_tasks
 INDEXED BY background_coding_tasks_one_unsettled_child
 WHERE session_id = ?1
   AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')
   AND parent_acknowledged_at_milliseconds IS NULL";
// Keep unknown roots isolated. An acknowledgement only removes the matching
// parent's dispatch barrier and cannot clear an interrupted release.
const PENDING_ROOT_SQL: &str = "SELECT child_session_id, lifetime FROM background_coding_roots AS r
 WHERE session_id = ?1 AND lifetime IN ('release_pending', 'outcome_unknown')
   AND (lifetime = 'release_pending' OR NOT EXISTS (
       SELECT 1 FROM background_coding_tasks AS t
       WHERE t.session_id = r.session_id AND t.child_session_id = r.child_session_id
         AND t.state = 'outcome_unknown' AND t.parent_acknowledged_at_milliseconds IS NOT NULL
   ))
 LIMIT 1";

pub(super) fn initialize_coding_schema(connection: &Connection) -> Result<(), SqliteJournalError> {
    for sql in [
        ROOTS_SQL,
        TASKS_SQL,
        UNSETTLED_INDEX_SQL,
        CHILD_INDEX_SQL,
        PENDING_ROOT_INDEX_SQL,
    ] {
        connection.execute_batch(sql).map_err(map_sqlite)?;
    }
    Ok(())
}

pub(super) fn validate_coding_schema(connection: &Connection) -> Result<(), SqliteJournalError> {
    for (kind, name, table, expected) in [
        (
            "table",
            "background_coding_roots",
            "background_coding_roots",
            ROOTS_SQL,
        ),
        (
            "table",
            "background_coding_tasks",
            "background_coding_tasks",
            TASKS_SQL,
        ),
        (
            "index",
            "background_coding_tasks_one_unsettled_child",
            "background_coding_tasks",
            UNSETTLED_INDEX_SQL,
        ),
        (
            "index",
            "background_coding_tasks_child",
            "background_coding_tasks",
            CHILD_INDEX_SQL,
        ),
        (
            "index",
            "background_coding_roots_pending",
            "background_coding_roots",
            PENDING_ROOT_INDEX_SQL,
        ),
    ] {
        let actual = connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = ?1 AND name = ?2 AND tbl_name = ?3",
                params![kind, name, table],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        if actual.as_deref() != Some(expected) {
            return Err(corrupt(format!(
                "background coding schema object {name} is missing or differs from the canonical schema"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundCodingObjectFormat {
    Sha1,
    Sha256,
}

impl BackgroundCodingObjectFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }
    fn parse(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "sha1" => Ok(Self::Sha1),
            "sha256" => Ok(Self::Sha256),
            _ => Err(corrupt("unknown background coding object format")),
        }
    }
}

/// Four fields from the platform's linux-root-v1 directory identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundCodingFileIdentity {
    pub device: u64,
    pub inode: u64,
    pub mode: u64,
    pub uid: u64,
}

/// The effective conversion settings captured by Git workspace preparation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundCodingMaterializationPolicy {
    pub autocrlf: String,
    pub eol: String,
    pub safecrlf: String,
    pub check_roundtrip_encoding: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundCodingSetupPhase {
    Allocated,
    Prepared,
    Published,
    ChildBound,
}

impl BackgroundCodingSetupPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allocated => "allocated",
            Self::Prepared => "prepared",
            Self::Published => "published",
            Self::ChildBound => "child_bound",
        }
    }
    fn parse(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "allocated" => Ok(Self::Allocated),
            "prepared" => Ok(Self::Prepared),
            "published" => Ok(Self::Published),
            "child_bound" => Ok(Self::ChildBound),
            _ => Err(corrupt("unknown background coding setup phase")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundCodingRootLifetime {
    Preparing,
    Retained,
    ReleasePending,
    Released,
    OutcomeUnknown,
}

impl BackgroundCodingRootLifetime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Retained => "retained",
            Self::ReleasePending => "release_pending",
            Self::Released => "released",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
    fn parse(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "preparing" => Ok(Self::Preparing),
            "retained" => Ok(Self::Retained),
            "release_pending" => Ok(Self::ReleasePending),
            "released" => Ok(Self::Released),
            "outcome_unknown" => Ok(Self::OutcomeUnknown),
            _ => Err(corrupt("unknown background coding root lifetime")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundCodingTaskState {
    Preparing,
    Running,
    StopRequested,
    Completed,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
}

impl BackgroundCodingTaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::StopRequested => "stop_requested",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
    fn parse(value: &str) -> Result<Self, SqliteJournalError> {
        match value {
            "preparing" => Ok(Self::Preparing),
            "running" => Ok(Self::Running),
            "stop_requested" => Ok(Self::StopRequested),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            "timed_out" => Ok(Self::TimedOut),
            "failed" => Ok(Self::Failed),
            "outcome_unknown" => Ok(Self::OutcomeUnknown),
            _ => Err(corrupt("unknown background coding task state")),
        }
    }
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Cancelled
                | Self::TimedOut
                | Self::Failed
                | Self::OutcomeUnknown
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundCodingRootSpec {
    pub child_session_id: String,
    pub root_owner_task_id: String,
    pub base_commit: String,
    pub object_format: BackgroundCodingObjectFormat,
    pub materialization_policy: BackgroundCodingMaterializationPolicy,
    pub owner_container_path: String,
    pub owner_container_identity: BackgroundCodingFileIdentity,
    pub workspace_id: String,
    pub root_identity: BackgroundCodingFileIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundCodingRoot {
    pub spec: BackgroundCodingRootSpec,
    pub setup_phase: BackgroundCodingSetupPhase,
    pub lifetime: BackgroundCodingRootLifetime,
    pub created_at_milliseconds: i64,
    pub updated_at_milliseconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundCodingTaskSpec {
    pub task_id: String,
    pub child_session_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub tool_call_id: String,
    pub effect_id: String,
    pub intent_digest: String,
    pub task: String,
    pub acceptance: String,
    pub model: String,
    pub effort: Option<String>,
    pub child_turn_id: String,
    pub start_command_id: String,
    pub deadline_at_milliseconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundCodingTask {
    pub spec: BackgroundCodingTaskSpec,
    pub start_sequence: Option<u64>,
    pub observed_end_sequence: Option<u64>,
    pub state: BackgroundCodingTaskState,
    pub terminal_json: Option<String>,
    pub parent_acknowledged_at_milliseconds: Option<i64>,
    pub admitted_at_milliseconds: i64,
    pub updated_at_milliseconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundCodingDispatchBarrier {
    TaskOutcomeUnknown {
        task_id: String,
    },
    RootPending {
        child_session_id: String,
        lifetime: BackgroundCodingRootLifetime,
    },
}

fn conflict(task_id: &str, detail: impl Into<String>) -> SqliteJournalError {
    SqliteJournalError::BackgroundCodingTaskConflict {
        task_id: task_id.to_owned(),
        detail: detail.into(),
    }
}

fn missing(id: &str) -> SqliteJournalError {
    SqliteJournalError::BackgroundCodingTaskNotFound {
        task_id: id.to_owned(),
    }
}

fn unknown(task_id: &str, error: impl std::fmt::Display) -> SqliteJournalError {
    SqliteJournalError::BackgroundCodingTaskCommitOutcomeUnknown {
        task_id: task_id.to_owned(),
        detail: error.to_string(),
    }
}

fn encode<T: Serialize>(value: &T) -> Result<String, SqliteJournalError> {
    serde_json::to_string(value).map_err(|error| SqliteJournalError::Codec {
        detail: error.to_string(),
    })
}

fn validate_child(value: &str) -> bool {
    value.strip_prefix("coding-").is_some_and(|suffix| {
        suffix.len() == 24
            && suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(super) fn validate_root(spec: &BackgroundCodingRootSpec) -> Result<(), SqliteJournalError> {
    let expected = match spec.object_format {
        BackgroundCodingObjectFormat::Sha1 => 40,
        BackgroundCodingObjectFormat::Sha256 => 64,
    };
    if !validate_child(&spec.child_session_id)
        || spec.root_owner_task_id.is_empty()
        || spec.base_commit.len() != expected
        || !spec
            .base_commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !Path::new(&spec.owner_container_path).is_absolute()
        || spec.workspace_id.is_empty()
        || encode(&spec.materialization_policy)?.len() > 8192
    {
        return Err(conflict(
            &spec.root_owner_task_id,
            "invalid root identity, namespace, commit, or materialization policy",
        ));
    }
    Ok(())
}

fn validate_task(spec: &BackgroundCodingTaskSpec) -> Result<(), SqliteJournalError> {
    if !validate_child(&spec.child_session_id)
        || spec.task_id.is_empty()
        || spec.turn_id.is_empty()
        || spec.attempt_id.is_empty()
        || spec.tool_call_id.is_empty()
        || spec.effect_id.is_empty()
        || spec.intent_digest.is_empty()
        || spec.child_turn_id.is_empty()
        || spec.start_command_id.is_empty()
        || spec.model.is_empty()
        || spec.task.trim().is_empty()
        || spec.task.len() > 8192
        || spec.acceptance.trim().is_empty()
        || spec.acceptance.len() > 8192
    {
        return Err(conflict(
            &spec.task_id,
            "invalid coding task identity or bounded input",
        ));
    }
    Ok(())
}

fn coding_gate(
    connection: &Connection,
    session: &str,
    task_id: &str,
) -> Result<(), SqliteJournalError> {
    match coding_dispatch_barrier(connection, session)? {
        Some(BackgroundCodingDispatchBarrier::TaskOutcomeUnknown { task_id }) => {
            return Err(conflict(&task_id, "parent has an outcome-unknown task"));
        }
        Some(BackgroundCodingDispatchBarrier::RootPending {
            child_session_id,
            lifetime,
        }) => {
            return Err(conflict(
                &child_session_id,
                format!(
                    "parent has a root awaiting resolution ({})",
                    lifetime.as_str()
                ),
            ));
        }
        None => {}
    }
    let active: i64 = connection
        .query_row(UNSETTLED_COUNT_SQL, [session], |row| row.get(0))
        .map_err(map_sqlite)?;
    if active >= MAX_BACKGROUND_CODING_TASKS as i64 {
        return Err(conflict(
            task_id,
            format!("parent already has {MAX_BACKGROUND_CODING_TASKS} unsettled tasks"),
        ));
    }
    Ok(())
}

fn insert_task(
    transaction: &Transaction<'_>,
    session: &str,
    spec: &BackgroundCodingTaskSpec,
    now: i64,
) -> Result<(), SqliteJournalError> {
    let result = transaction.execute(
        "INSERT INTO background_coding_tasks(
            session_id, task_id, child_session_id, turn_id, attempt_id, tool_call_id,
            effect_id, intent_digest, task, acceptance, model, effort, child_turn_id,
            start_command_id, start_sequence, observed_end_sequence, state, terminal_json,
            admitted_at_milliseconds, deadline_at_milliseconds, updated_at_milliseconds
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                   NULL, NULL, 'preparing', NULL, ?15, ?16, ?15)",
        params![
            session,
            spec.task_id,
            spec.child_session_id,
            spec.turn_id,
            spec.attempt_id,
            spec.tool_call_id,
            spec.effect_id,
            spec.intent_digest,
            spec.task,
            spec.acceptance,
            spec.model,
            spec.effort,
            spec.child_turn_id,
            spec.start_command_id,
            now,
            spec.deadline_at_milliseconds
        ],
    );
    match result {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(ref code, _))
            if code.code == ErrorCode::ConstraintViolation =>
        {
            Err(conflict(
                &spec.task_id,
                "task, original attempt/effect, or unsettled child is already bound",
            ))
        }
        Err(error) => Err(map_sqlite(error)),
    }
}

struct RootRow {
    child: String,
    owner: String,
    base: String,
    format: String,
    policy: String,
    container: String,
    container_identity: String,
    workspace: String,
    identity: String,
    phase: String,
    lifetime: String,
    created: i64,
    updated: i64,
}

fn root_row(row: &Row<'_>) -> rusqlite::Result<RootRow> {
    Ok(RootRow {
        child: row.get(0)?,
        owner: row.get(1)?,
        base: row.get(2)?,
        format: row.get(3)?,
        policy: row.get(4)?,
        container: row.get(5)?,
        container_identity: row.get(6)?,
        workspace: row.get(7)?,
        identity: row.get(8)?,
        phase: row.get(9)?,
        lifetime: row.get(10)?,
        created: row.get(11)?,
        updated: row.get(12)?,
    })
}

fn decode_root(row: RootRow) -> Result<BackgroundCodingRoot, SqliteJournalError> {
    let json =
        |error: serde_json::Error| corrupt(format!("invalid background coding root JSON: {error}"));
    let spec = BackgroundCodingRootSpec {
        child_session_id: row.child,
        root_owner_task_id: row.owner,
        base_commit: row.base,
        object_format: BackgroundCodingObjectFormat::parse(&row.format)?,
        materialization_policy: serde_json::from_str(&row.policy).map_err(json)?,
        owner_container_path: row.container,
        owner_container_identity: serde_json::from_str(&row.container_identity).map_err(json)?,
        workspace_id: row.workspace,
        root_identity: serde_json::from_str(&row.identity).map_err(json)?,
    };
    validate_root(&spec).map_err(|error| corrupt(error.to_string()))?;
    Ok(BackgroundCodingRoot {
        spec,
        setup_phase: BackgroundCodingSetupPhase::parse(&row.phase)?,
        lifetime: BackgroundCodingRootLifetime::parse(&row.lifetime)?,
        created_at_milliseconds: row.created,
        updated_at_milliseconds: row.updated,
    })
}

const ROOT_COLUMNS: &str = "child_session_id, root_owner_task_id, base_commit, object_format,
    materialization_policy_json, owner_container_path, owner_container_identity_json,
    workspace_id, root_identity_json, setup_phase, lifetime, created_at_milliseconds,
    updated_at_milliseconds";

pub(super) fn load_coding_root(
    connection: &Connection,
    session: &str,
    child: &str,
) -> Result<BackgroundCodingRoot, SqliteJournalError> {
    let sql = format!(
        "SELECT {ROOT_COLUMNS} FROM background_coding_roots WHERE session_id = ?1 AND child_session_id = ?2"
    );
    let row = connection
        .query_row(&sql, params![session, child], root_row)
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| missing(child))?;
    decode_root(row)
}

struct TaskRow {
    spec: BackgroundCodingTaskSpec,
    start: Option<i64>,
    end: Option<i64>,
    state: String,
    terminal: Option<String>,
    acknowledged: Option<i64>,
    admitted: i64,
    updated: i64,
}

fn task_row(row: &Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        spec: BackgroundCodingTaskSpec {
            task_id: row.get(0)?,
            child_session_id: row.get(1)?,
            turn_id: row.get(2)?,
            attempt_id: row.get(3)?,
            tool_call_id: row.get(4)?,
            effect_id: row.get(5)?,
            intent_digest: row.get(6)?,
            task: row.get(7)?,
            acceptance: row.get(8)?,
            model: row.get(9)?,
            effort: row.get(10)?,
            child_turn_id: row.get(11)?,
            start_command_id: row.get(12)?,
            deadline_at_milliseconds: row.get(18)?,
        },
        start: row.get(13)?,
        end: row.get(14)?,
        state: row.get(15)?,
        terminal: row.get(16)?,
        acknowledged: row.get(20)?,
        admitted: row.get(17)?,
        updated: row.get(19)?,
    })
}

fn decode_task(row: TaskRow) -> Result<BackgroundCodingTask, SqliteJournalError> {
    validate_task(&row.spec).map_err(|error| corrupt(error.to_string()))?;
    if let Some(json) = &row.terminal {
        serde_json::from_str::<serde_json::Value>(json).map_err(|error| {
            corrupt(format!("invalid background coding terminal JSON: {error}"))
        })?;
    }
    Ok(BackgroundCodingTask {
        spec: row.spec,
        start_sequence: row
            .start
            .map(|v| from_sqlite_u64(v, "coding start sequence"))
            .transpose()?,
        observed_end_sequence: row
            .end
            .map(|v| from_sqlite_u64(v, "coding end sequence"))
            .transpose()?,
        state: BackgroundCodingTaskState::parse(&row.state)?,
        terminal_json: row.terminal,
        parent_acknowledged_at_milliseconds: row.acknowledged,
        admitted_at_milliseconds: row.admitted,
        updated_at_milliseconds: row.updated,
    })
}

const TASK_COLUMNS: &str = "task_id, child_session_id, turn_id, attempt_id, tool_call_id,
    effect_id, intent_digest, task, acceptance, model, effort, child_turn_id, start_command_id,
    start_sequence, observed_end_sequence, state, terminal_json, admitted_at_milliseconds,
    deadline_at_milliseconds, updated_at_milliseconds, parent_acknowledged_at_milliseconds";

// Unary + removes the TEXT affinity of attempt_id so SQLite can use both
// columns of execution_events_by_attempt for the JSON expression lookup.
fn latest_task_sql() -> String {
    format!(
        "WITH admissions AS (
            SELECT t.rowid AS position, t.task_id = r.root_owner_task_id AS original,
                   e.sequence AS dispatch
            FROM background_coding_tasks AS t
            JOIN background_coding_roots AS r USING (session_id, child_session_id)
            LEFT JOIN execution_events AS e
              ON e.session_id = t.session_id
             AND json_extract(e.payload_json, '$.payload.attempt_id') IS NOT NULL
             AND json_extract(e.payload_json, '$.payload.attempt_id') = +t.attempt_id
             AND json_extract(e.payload_json, '$.kind') = 'ToolEffectExecutionStarted'
             AND json_extract(e.payload_json, '$.payload.effect_id') = t.effect_id
             AND e.turn_id = t.turn_id
             AND json_extract(e.payload_json, '$.payload.tool_call_id') = t.tool_call_id
             AND json_extract(e.payload_json, '$.payload.intent_digest') = t.intent_digest
            WHERE t.session_id = ?1 AND t.child_session_id = ?2
         ), bounds AS (
            SELECT min(position) = min(position) FILTER (WHERE original) AS owner_first,
                   max(position) AS last_position, max(dispatch) AS last_dispatch
            FROM admissions
         )
         SELECT {TASK_COLUMNS}, owner_first AND
                (SELECT dispatch FROM admissions WHERE position = last_position) IS last_dispatch
                AS order_confirmed
         FROM background_coding_tasks, bounds WHERE rowid = last_position"
    )
}

fn load_coding_task(
    connection: &Connection,
    session: &str,
    task: &str,
) -> Result<BackgroundCodingTask, SqliteJournalError> {
    let sql = format!(
        "SELECT {TASK_COLUMNS} FROM background_coding_tasks WHERE session_id = ?1 AND task_id = ?2"
    );
    let row = connection
        .query_row(&sql, params![session, task], task_row)
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| missing(task))?;
    decode_task(row)
}

pub(super) fn validate_session_coding_facts(
    connection: &Connection,
    session: &SessionId,
) -> Result<(), SqliteJournalError> {
    let sql = format!("SELECT {ROOT_COLUMNS} FROM background_coding_roots WHERE session_id = ?1");
    let mut statement = connection.prepare(&sql).map_err(map_sqlite)?;
    let roots = statement
        .query_map([session.as_str()], root_row)
        .map_err(map_sqlite)?;
    for root in roots {
        let root = decode_root(root.map_err(map_sqlite)?)?;
        let owner: Option<String> = connection.query_row(
            "SELECT child_session_id FROM background_coding_tasks WHERE session_id = ?1 AND task_id = ?2",
            params![session.as_str(), root.spec.root_owner_task_id], |row| row.get(0),
        ).optional().map_err(map_sqlite)?;
        if owner.as_deref() != Some(root.spec.child_session_id.as_str()) {
            return Err(corrupt(
                "background coding root owner does not point to its original child",
            ));
        }
    }
    let sql = format!("SELECT {TASK_COLUMNS} FROM background_coding_tasks WHERE session_id = ?1");
    let mut statement = connection.prepare(&sql).map_err(map_sqlite)?;
    let tasks = statement
        .query_map([session.as_str()], task_row)
        .map_err(map_sqlite)?;
    for task in tasks {
        decode_task(task.map_err(map_sqlite)?)?;
    }
    Ok(())
}

pub(super) fn validate_all_coding_facts(connection: &Connection) -> Result<(), SqliteJournalError> {
    let mut statement = connection
        .prepare("SELECT session_id FROM runtime_sessions")
        .map_err(map_sqlite)?;
    let sessions = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?;
    for session in sessions {
        let id = SessionId::new(session.map_err(map_sqlite)?)
            .map_err(|error| corrupt(error.to_string()))?;
        validate_session_coding_facts(connection, &id)?;
    }
    Ok(())
}

fn commit_task(
    transaction: Transaction<'_>,
    observer: &mut Option<CommitObserver>,
    id: &str,
) -> Result<(), SqliteJournalError> {
    notify(observer, SqliteCommitStage::BeforeCommit);
    transaction.commit().map_err(|error| unknown(id, error))?;
    notify(observer, SqliteCommitStage::AfterCommitBeforeAcknowledge);
    Ok(())
}

impl SqliteRuntimeJournal {
    /// Admit a new, already allocated root and its original invocation atomically.
    pub fn prepare_background_coding_task(
        &mut self,
        root: &BackgroundCodingRootSpec,
        task: &BackgroundCodingTaskSpec,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        validate_root(root)?;
        validate_task(task)?;
        if root.root_owner_task_id != task.task_id || root.child_session_id != task.child_session_id
        {
            return Err(conflict(
                &task.task_id,
                "new root and original task identities differ",
            ));
        }
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        coding_gate(&tx, self.session_id.as_str(), &task.task_id)?;
        let inserted = tx.execute(
            "INSERT INTO background_coding_roots(
                session_id, child_session_id, root_owner_task_id, base_commit, object_format,
                materialization_policy_json, owner_container_path, owner_container_identity_json,
                workspace_id, root_identity_json, setup_phase, lifetime,
                created_at_milliseconds, updated_at_milliseconds
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                       'allocated', 'preparing', ?11, ?11)",
            params![
                self.session_id.as_str(),
                root.child_session_id,
                root.root_owner_task_id,
                root.base_commit,
                root.object_format.as_str(),
                encode(&root.materialization_policy)?,
                root.owner_container_path,
                encode(&root.owner_container_identity)?,
                root.workspace_id,
                encode(&root.root_identity)?,
                now
            ],
        );
        match inserted {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(ref code, _))
                if code.code == ErrorCode::ConstraintViolation =>
            {
                return Err(conflict(
                    &task.task_id,
                    "root child or owner identity is already bound",
                ));
            }
            Err(error) => return Err(map_sqlite(error)),
        }
        insert_task(&tx, self.session_id.as_str(), task, now)?;
        commit_task(tx, observer, &task.task_id)?;
        self.background_coding_task(&task.task_id)
            .map_err(|error| unknown(&task.task_id, error))
    }

    /// Admit a new invocation only against the existing original root, owner and commit.
    pub fn prepare_background_coding_continuation_task(
        &mut self,
        task: &BackgroundCodingTaskSpec,
        expected_root_owner_task_id: &str,
        expected_base_commit: &str,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        validate_task(task)?;
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        coding_gate(&tx, self.session_id.as_str(), &task.task_id)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), &task.child_session_id)?;
        if root.spec.root_owner_task_id != expected_root_owner_task_id
            || root.spec.base_commit != expected_base_commit
            || root.setup_phase != BackgroundCodingSetupPhase::ChildBound
            || root.lifetime != BackgroundCodingRootLifetime::Retained
        {
            return Err(conflict(
                &task.task_id,
                "continuation does not match an available original child, owner and commit",
            ));
        }
        insert_task(&tx, self.session_id.as_str(), task, now)?;
        commit_task(tx, observer, &task.task_id)?;
        self.background_coding_task(&task.task_id)
            .map_err(|error| unknown(&task.task_id, error))
    }

    pub fn background_coding_root(
        &self,
        child_session_id: &str,
    ) -> Result<BackgroundCodingRoot, SqliteJournalError> {
        load_coding_root(&self.connection, self.session_id.as_str(), child_session_id)
    }

    pub fn background_coding_task(
        &self,
        task_id: &str,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        load_coding_task(&self.connection, self.session_id.as_str(), task_id)
    }

    /// Return the last admission for this parent's child, even if it never started.
    pub fn latest_background_coding_task(
        &self,
        child_session_id: &str,
    ) -> Result<Option<BackgroundCodingTask>, SqliteJournalError> {
        // The owner records each parent effect start before admitting its task.
        // Direct journal admissions can lack those events. Both admission paths
        // append in an immediate transaction, and tasks are only deleted with
        // their parent. Reject an insertion order that contradicts the original
        // root binding or the latest recorded parent dispatch.
        let row = self
            .connection
            .query_row(
                &latest_task_sql(),
                params![self.session_id.as_str(), child_session_id],
                |row| Ok((task_row(row)?, row.get::<_, bool>("order_confirmed")?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        match row {
            None => Ok(None),
            Some((row, true)) => decode_task(row).map(Some),
            Some((_, false)) => Err(corrupt(
                "background coding task admission order conflicts with the root or parent dispatch",
            )),
        }
    }

    pub fn list_background_coding_tasks(
        &self,
    ) -> Result<Vec<BackgroundCodingTask>, SqliteJournalError> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM background_coding_tasks WHERE session_id = ?1 ORDER BY admitted_at_milliseconds, task_id"
        );
        let mut statement = self.connection.prepare(&sql).map_err(map_sqlite)?;
        let rows = statement
            .query_map([self.session_id.as_str()], task_row)
            .map_err(map_sqlite)?;
        rows.map(|row| decode_task(row.map_err(map_sqlite)?))
            .collect()
    }

    /// A user can set an unknown task aside without changing its result or authorizing cleanup.
    pub fn acknowledge_background_coding_task(
        &mut self,
        task_id: &str,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        let session = self.session_id.as_str();
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let mut task = load_coding_task(&tx, session, task_id)?;
        let root = load_coding_root(&tx, session, &task.spec.child_session_id)?;
        if task.state != BackgroundCodingTaskState::OutcomeUnknown
            || root.lifetime != BackgroundCodingRootLifetime::OutcomeUnknown
        {
            return Err(conflict(
                task_id,
                "only an unknown coding task with an unknown workspace can be acknowledged",
            ));
        }
        if task.parent_acknowledged_at_milliseconds.is_some() {
            return Ok(task);
        }
        let now = background_timestamp_milliseconds()?;
        tx.execute(
            "UPDATE background_coding_tasks SET parent_acknowledged_at_milliseconds = ?3
             WHERE session_id = ?1 AND task_id = ?2",
            params![session, task_id, now],
        )
        .map_err(map_sqlite)?;
        commit_task(tx, &mut self.commit_observer, task_id)?;
        task.parent_acknowledged_at_milliseconds = Some(now);
        Ok(task)
    }

    /// Pending releases and unacknowledged unknown work block parent dispatch.
    pub fn background_coding_dispatch_barrier(
        &self,
    ) -> Result<Option<BackgroundCodingDispatchBarrier>, SqliteJournalError> {
        coding_dispatch_barrier(&self.connection, self.session_id.as_str())
    }
}

impl ToolOutputStore {
    /// Read the admitted task's original intent, including while its parent
    /// effect is still running. This does not authorize reading a child result.
    pub fn read_background_coding_task_intent(
        &self,
        task_id: &str,
    ) -> Result<codepursuit_core::ToolIntent, SqliteJournalError> {
        use super::research_result::{ATTEMPT_EFFECT_SQL, decode_research_event};
        use codepursuit_core::ReducerEvent;

        let mut connection = super::research_result::open_research_database(&self.database_path)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&tx)?;
        let task = load_coding_task(&tx, self.session_id.as_str(), task_id)?;
        let original = {
            let mut statement = tx.prepare(ATTEMPT_EFFECT_SQL).map_err(map_sqlite)?;
            let mut rows = statement
                .query(params![self.session_id.as_str(), task.spec.attempt_id])
                .map_err(map_sqlite)?;
            let mut original = None;
            while let Some(row) = rows.next().map_err(map_sqlite)? {
                let turn: String = row.get(1).map_err(map_sqlite)?;
                if turn != task.spec.turn_id {
                    continue;
                }
                let payload: String = row.get(2).map_err(map_sqlite)?;
                if let ReducerEvent::ToolIntentRecorded {
                    tool_call_id,
                    intent,
                    ..
                } = decode_research_event(&payload)?
                    && tool_call_id.as_str() == task.spec.tool_call_id
                    && intent.normalized_operation() == "agent.coding"
                    && intent.digest().as_str() == task.spec.intent_digest
                    && intent
                        .effects()
                        .iter()
                        .any(|effect| effect.effect_id().as_str() == task.spec.effect_id)
                {
                    original = Some(intent);
                    break;
                }
            }
            original
                .ok_or_else(|| conflict(task_id, "original coding task intent is unavailable"))?
        };
        tx.commit().map_err(map_sqlite)?;
        Ok(original)
    }

    /// Resolve a task and its retained workspace in this handle's parent Session.
    /// The caller holds the parent owner and acquires the child owner before filesystem reads.
    pub fn read_background_coding_workspace(
        &self,
        task_id: &str,
    ) -> Result<(BackgroundCodingTask, BackgroundCodingRoot, PathBuf), SqliteJournalError> {
        let mut connection = super::research_result::open_research_database(&self.database_path)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&tx)?;
        let task = load_coding_task(&tx, self.session_id.as_str(), task_id)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), &task.spec.child_session_id)?;
        tx.commit().map_err(map_sqlite)?;
        Ok((task, root, self.database_path.clone()))
    }

    /// Read the original root binding in this handle's parent Session.
    pub fn read_background_coding_root(
        &self,
        child_session_id: &str,
    ) -> Result<BackgroundCodingRoot, SqliteJournalError> {
        let mut connection = super::research_result::open_research_database(&self.database_path)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&tx)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), child_session_id)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(root)
    }

    /// Look up this parent's background invocation by its original attempt/effect.
    /// The caller first validates the committed launch with `read_coding_invocation`.
    /// `None` also permits callers to handle an ordinary foreground coding invocation.
    pub fn read_background_coding_task(
        &self,
        attempt_id: &ModelAttemptId,
        effect_id: &EffectId,
    ) -> Result<Option<BackgroundCodingTask>, SqliteJournalError> {
        let mut connection = super::research_result::open_research_database(&self.database_path)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_contract(&tx)?;
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM background_coding_tasks
            WHERE session_id = ?1 AND attempt_id = ?2 AND effect_id = ?3"
        );
        let row = tx
            .query_row(
                &sql,
                params![
                    self.session_id.as_str(),
                    attempt_id.as_str(),
                    effect_id.as_str()
                ],
                task_row,
            )
            .optional()
            .map_err(map_sqlite)?;
        let task = row.map(decode_task).transpose()?;
        tx.commit().map_err(map_sqlite)?;
        Ok(task)
    }
}

pub(crate) fn coding_dispatch_barrier(
    connection: &Connection,
    session: &str,
) -> Result<Option<BackgroundCodingDispatchBarrier>, SqliteJournalError> {
    let task = connection
        .query_row(UNKNOWN_TASK_SQL, [session], |row| row.get::<_, String>(0))
        .optional()
        .map_err(map_sqlite)?;
    if let Some(task_id) = task {
        return Ok(Some(BackgroundCodingDispatchBarrier::TaskOutcomeUnknown {
            task_id,
        }));
    }
    let root = connection
        .query_row(PENDING_ROOT_SQL, [session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(map_sqlite)?;
    if let Some((child_session_id, lifetime)) = root {
        return Ok(Some(BackgroundCodingDispatchBarrier::RootPending {
            child_session_id,
            lifetime: BackgroundCodingRootLifetime::parse(&lifetime)?,
        }));
    }
    Ok(None)
}

impl SqliteRuntimeJournal {
    /// Persist exactly the next confirmed stage of the original root.
    pub fn advance_background_coding_root(
        &mut self,
        task_id: &str,
        next: BackgroundCodingSetupPhase,
    ) -> Result<BackgroundCodingRoot, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let task = load_coding_task(&tx, self.session_id.as_str(), task_id)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), &task.spec.child_session_id)?;
        if root.spec.root_owner_task_id != task_id
            || !matches!(
                task.state,
                BackgroundCodingTaskState::Preparing | BackgroundCodingTaskState::StopRequested
            )
        {
            return Err(conflict(
                task_id,
                "only the original preparing task can confirm a root stage",
            ));
        }
        if root.setup_phase == next
            && (root.lifetime == BackgroundCodingRootLifetime::Preparing
                || (next == BackgroundCodingSetupPhase::ChildBound
                    && root.lifetime == BackgroundCodingRootLifetime::Retained))
        {
            return Ok(root);
        }
        if root.lifetime != BackgroundCodingRootLifetime::Preparing {
            return Err(conflict(task_id, "root is no longer preparing"));
        }
        let previous = match next {
            BackgroundCodingSetupPhase::Prepared => BackgroundCodingSetupPhase::Allocated,
            BackgroundCodingSetupPhase::Published => BackgroundCodingSetupPhase::Prepared,
            BackgroundCodingSetupPhase::ChildBound => BackgroundCodingSetupPhase::Published,
            BackgroundCodingSetupPhase::Allocated => {
                return Err(conflict(task_id, "allocated is the admission stage"));
            }
        };
        if root.setup_phase != previous {
            return Err(conflict(
                task_id,
                "root stage does not follow the last confirmed stage",
            ));
        }
        let lifetime = if next == BackgroundCodingSetupPhase::ChildBound {
            BackgroundCodingRootLifetime::Retained
        } else {
            BackgroundCodingRootLifetime::Preparing
        };
        tx.execute(
            "UPDATE background_coding_roots SET setup_phase = ?3, lifetime = ?4,
             updated_at_milliseconds = ?5 WHERE session_id = ?1 AND child_session_id = ?2",
            params![
                self.session_id.as_str(),
                task.spec.child_session_id,
                next.as_str(),
                lifetime.as_str(),
                now
            ],
        )
        .map_err(map_sqlite)?;
        commit_task(tx, observer, task_id)?;
        self.background_coding_root(&task.spec.child_session_id)
            .map_err(|error| unknown(task_id, error))
    }

    /// Record the actual child Turn acceptance sequence before allowing its first request.
    pub fn mark_background_coding_task_started(
        &mut self,
        task_id: &str,
        start_sequence: u64,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        let sequence = to_sqlite_u64(start_sequence, "coding start sequence")?;
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let task = load_coding_task(&tx, self.session_id.as_str(), task_id)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), &task.spec.child_session_id)?;
        if let Some(existing) = task.start_sequence {
            if existing == start_sequence
                && matches!(
                    task.state,
                    BackgroundCodingTaskState::Running | BackgroundCodingTaskState::StopRequested
                )
            {
                return Ok(task);
            }
            return Err(conflict(
                task_id,
                "a different child start was already recorded",
            ));
        }
        if !matches!(
            task.state,
            BackgroundCodingTaskState::Preparing | BackgroundCodingTaskState::StopRequested
        ) || root.setup_phase != BackgroundCodingSetupPhase::ChildBound
            || root.lifetime != BackgroundCodingRootLifetime::Retained
        {
            return Err(conflict(
                task_id,
                "child start requires the original bound, retained root",
            ));
        }
        let state = if task.state == BackgroundCodingTaskState::StopRequested {
            BackgroundCodingTaskState::StopRequested
        } else {
            BackgroundCodingTaskState::Running
        };
        tx.execute(
            "UPDATE background_coding_tasks SET state = ?3, start_sequence = ?4, updated_at_milliseconds = ?5
             WHERE session_id = ?1 AND task_id = ?2",
            params![self.session_id.as_str(), task_id, state.as_str(), sequence, now],
        ).map_err(map_sqlite)?;
        commit_task(tx, observer, task_id)?;
        self.background_coding_task(task_id)
            .map_err(|error| unknown(task_id, error))
    }

    pub fn mark_background_coding_task_stop_requested(
        &mut self,
        task_id: &str,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let task = load_coding_task(&tx, self.session_id.as_str(), task_id)?;
        if task.state == BackgroundCodingTaskState::StopRequested || task.state.is_terminal() {
            return Ok(task);
        }
        tx.execute(
            "UPDATE background_coding_tasks SET state = 'stop_requested', updated_at_milliseconds = ?3
             WHERE session_id = ?1 AND task_id = ?2",
            params![self.session_id.as_str(), task_id, now],
        ).map_err(map_sqlite)?;
        commit_task(tx, observer, task_id)?;
        self.background_coding_task(task_id)
            .map_err(|error| unknown(task_id, error))
    }

    /// Save this invocation's final fact and the root's actual cleanup state together.
    pub fn record_background_coding_task_terminal(
        &mut self,
        task_id: &str,
        state: BackgroundCodingTaskState,
        terminal_json: &str,
        observed_end_sequence: Option<u64>,
    ) -> Result<BackgroundCodingTask, SqliteJournalError> {
        if !state.is_terminal()
            || terminal_json.len() > 65536
            || serde_json::from_str::<serde_json::Value>(terminal_json).is_err()
        {
            return Err(conflict(
                task_id,
                "terminal state and bounded JSON are required",
            ));
        }
        let end = observed_end_sequence
            .map(|v| to_sqlite_u64(v, "coding end sequence"))
            .transpose()?;
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let task = load_coding_task(&tx, self.session_id.as_str(), task_id)?;
        if task.state.is_terminal() {
            if task.state == state
                && task.terminal_json.as_deref() == Some(terminal_json)
                && task.observed_end_sequence == observed_end_sequence
            {
                return Ok(task);
            }
            return Err(conflict(
                task_id,
                "task already has a different terminal fact",
            ));
        }
        if state == BackgroundCodingTaskState::Completed
            && (task.start_sequence.is_none() || observed_end_sequence.is_none())
        {
            return Err(conflict(
                task_id,
                "completed task requires its confirmed child start and end",
            ));
        }
        if observed_end_sequence
            .is_some_and(|end| task.start_sequence.is_none_or(|start| end < start))
        {
            return Err(conflict(
                task_id,
                "observed end is outside the confirmed child start",
            ));
        }
        let root = load_coding_root(&tx, self.session_id.as_str(), &task.spec.child_session_id)?;
        if !matches!(
            root.lifetime,
            BackgroundCodingRootLifetime::Preparing | BackgroundCodingRootLifetime::Retained
        ) {
            return Err(conflict(
                task_id,
                "root is already awaiting resolution or released",
            ));
        }
        tx.execute(
            "UPDATE background_coding_tasks SET state = ?3, terminal_json = ?4,
             observed_end_sequence = ?5, updated_at_milliseconds = ?6
             WHERE session_id = ?1 AND task_id = ?2",
            params![
                self.session_id.as_str(),
                task_id,
                state.as_str(),
                terminal_json,
                end,
                now
            ],
        )
        .map_err(map_sqlite)?;
        let lifetime = if state == BackgroundCodingTaskState::OutcomeUnknown {
            BackgroundCodingRootLifetime::OutcomeUnknown
        } else {
            BackgroundCodingRootLifetime::Retained
        };
        tx.execute(
            "UPDATE background_coding_roots SET lifetime = ?3, updated_at_milliseconds = ?4
             WHERE session_id = ?1 AND child_session_id = ?2",
            params![
                self.session_id.as_str(),
                task.spec.child_session_id,
                lifetime.as_str(),
                now
            ],
        )
        .map_err(map_sqlite)?;
        commit_task(tx, observer, task_id)?;
        self.background_coding_task(task_id)
            .map_err(|error| unknown(task_id, error))
    }

    /// Called on owner reopen, never on a read-only history or backup open.
    pub fn mark_nonterminal_background_coding_tasks_unknown(
        &mut self,
        reason: &str,
    ) -> Result<(), SqliteJournalError> {
        let terminal =
            encode(&serde_json::json!({ "state": "outcome_unknown", "reason": reason }))?;
        if terminal.len() > 65536 {
            return Err(conflict(
                "recovery",
                "recovery reason exceeds terminal bound",
            ));
        }
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        tx.execute(
            "UPDATE background_coding_roots SET lifetime = 'outcome_unknown', updated_at_milliseconds = ?2
             WHERE session_id = ?1 AND child_session_id IN (
                 SELECT child_session_id FROM background_coding_tasks WHERE session_id = ?1
                   AND state IN ('preparing', 'running', 'stop_requested')
             )",
            params![self.session_id.as_str(), now],
        ).map_err(map_sqlite)?;
        tx.execute(
            "UPDATE background_coding_tasks SET state = 'outcome_unknown', terminal_json = ?2,
             updated_at_milliseconds = ?3 WHERE session_id = ?1
             AND state IN ('preparing', 'running', 'stop_requested')",
            params![self.session_id.as_str(), terminal, now],
        )
        .map_err(map_sqlite)?;
        commit_task(tx, observer, self.session_id.as_str())
    }

    /// The caller must hold the owner/child locks and verify unsettled external effects.
    pub fn mark_background_coding_root_release_pending(
        &mut self,
        child_session_id: &str,
    ) -> Result<BackgroundCodingRoot, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), child_session_id)?;
        if root.lifetime == BackgroundCodingRootLifetime::ReleasePending {
            return Ok(root);
        }
        if root.lifetime != BackgroundCodingRootLifetime::Retained {
            return Err(conflict(
                child_session_id,
                "root is not available for release",
            ));
        }
        let unsettled: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM background_coding_tasks
             WHERE session_id = ?1 AND child_session_id = ?2
             AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown'))",
                params![self.session_id.as_str(), child_session_id],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        if unsettled {
            return Err(conflict(
                child_session_id,
                "root has an unsettled invocation",
            ));
        }
        tx.execute(
            "UPDATE background_coding_roots SET lifetime = 'release_pending', updated_at_milliseconds = ?3
             WHERE session_id = ?1 AND child_session_id = ?2",
            params![self.session_id.as_str(), child_session_id, now],
        ).map_err(map_sqlite)?;
        commit_task(tx, observer, child_session_id)?;
        self.background_coding_root(child_session_id)
            .map_err(|error| unknown(child_session_id, error))
    }

    /// The owner must hold both locks and verify that deletion never started
    /// and the original, identity-bound root is back in place and synced.
    pub fn cancel_background_coding_root_release(
        &mut self,
        child_session_id: &str,
    ) -> Result<BackgroundCodingRoot, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let changed = tx
            .execute(
                "UPDATE background_coding_roots SET lifetime = 'retained', updated_at_milliseconds = ?3
                 WHERE session_id = ?1 AND child_session_id = ?2 AND lifetime = 'release_pending'",
                params![self.session_id.as_str(), child_session_id, now],
            )
            .map_err(map_sqlite)?;
        if changed != 1 {
            return Err(conflict(child_session_id, "root release is not pending"));
        }
        commit_task(tx, observer, child_session_id)?;
        self.background_coding_root(child_session_id)
            .map_err(|error| unknown(child_session_id, error))
    }

    /// Only call after removing the identity-bound root and syncing its container.
    pub fn mark_background_coding_root_released(
        &mut self,
        child_session_id: &str,
    ) -> Result<BackgroundCodingRoot, SqliteJournalError> {
        let now = background_timestamp_milliseconds()?;
        let observer = &mut self.commit_observer;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let root = load_coding_root(&tx, self.session_id.as_str(), child_session_id)?;
        if root.lifetime == BackgroundCodingRootLifetime::Released {
            return Ok(root);
        }
        if root.lifetime != BackgroundCodingRootLifetime::ReleasePending {
            return Err(conflict(
                child_session_id,
                "root release has not been durably started",
            ));
        }
        tx.execute(
            "UPDATE background_coding_roots SET lifetime = 'released', updated_at_milliseconds = ?3
             WHERE session_id = ?1 AND child_session_id = ?2",
            params![self.session_id.as_str(), child_session_id, now],
        )
        .map_err(map_sqlite)?;
        commit_task(tx, observer, child_session_id)?;
        self.background_coding_root(child_session_id)
            .map_err(|error| unknown(child_session_id, error))
    }
}
