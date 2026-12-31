//! Per-Session Goal state and its durable Provider request meter.

use codepursuit_protocol::{ModelAttemptId, SessionId, TurnId};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const SQLITE_BUSY_TIMEOUT_MS: u64 = super::sqlite::SQLITE_BUSY_TIMEOUT_MS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    BudgetLimited,
    UsageLimited,
    Complete,
    Cleared,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::BudgetLimited => "budget_limited",
            Self::UsageLimited => "usage_limited",
            Self::Complete => "complete",
            Self::Cleared => "cleared",
        }
    }

    fn parse(value: &str) -> Result<Self, GoalStorageError> {
        match value {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "blocked" => Ok(Self::Blocked),
            "budget_limited" => Ok(Self::BudgetLimited),
            "usage_limited" => Ok(Self::UsageLimited),
            "complete" => Ok(Self::Complete),
            "cleared" => Ok(Self::Cleared),
            _ => Err(GoalStorageError::Corrupt(format!(
                "unknown Session Goal status {value:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGoal {
    pub generation: u64,
    pub objective: String,
    pub status: GoalStatus,
    pub reason: Option<String>,
    pub token_budget: Option<u64>,
    pub known_tokens: u64,
    pub unknown_requests: u64,
    pub accepted_turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalRequestContext {
    pub generation: u64,
    pub accepted_turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalRequestScope {
    ParentModel,
    Compaction,
    PermissionReview,
    ResearchChild,
    CodingChild,
}

impl GoalRequestScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::ParentModel => "parent_model",
            Self::Compaction => "compaction",
            Self::PermissionReview => "permission_review",
            Self::ResearchChild => "research_child",
            Self::CodingChild => "coding_child",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalRequestTicket {
    pub generation: u64,
    pub sequence: u64,
    pub attempt_id: ModelAttemptId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalDispatchDenial {
    Budget,
    UsageUnknown,
    BackgroundCodingUnresolved,
    Stopped,
    Stale,
}

impl GoalDispatchDenial {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Budget => {
                "Session Goal token budget reached; raise or remove the budget and resume"
            }
            Self::UsageUnknown => {
                "Session Goal has Provider usage that is unknown; a budgeted request cannot be sent"
            }
            Self::BackgroundCodingUnresolved => "background coding task or root awaits resolution",
            Self::Stopped => "Session Goal is paused or stopped",
            Self::Stale => "this work belongs to an older Session Goal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalDispatchStart {
    Unmetered,
    Allowed(GoalRequestTicket),
    Denied(GoalDispatchDenial),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalReportResult {
    Recorded(SessionGoal),
    RefusedBackground {
        live: u64,
        unknown: u64,
    },
    RefusedBackgroundCodingRoot {
        child_session_id: String,
        lifetime: super::sqlite::BackgroundCodingRootLifetime,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalStorageError {
    Sqlite(String),
    Poisoned,
    Invalid(&'static str),
    Conflict(String),
    Corrupt(String),
}

impl fmt::Display for GoalStorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(detail) => write!(formatter, "Session Goal storage failed: {detail}"),
            Self::Poisoned => write!(formatter, "Session Goal storage lock is poisoned"),
            Self::Invalid(detail) => write!(formatter, "invalid Session Goal: {detail}"),
            Self::Conflict(detail) => write!(formatter, "Session Goal change blocked: {detail}"),
            Self::Corrupt(detail) => write!(formatter, "Session Goal data is invalid: {detail}"),
        }
    }
}

impl Error for GoalStorageError {}

impl From<rusqlite::Error> for GoalStorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

/// One connection shared by the owner, reviewer, and supervised research children.
/// Calls hold its mutex only for a short SQLite transaction; no network call runs under it.
#[derive(Clone)]
pub struct SessionGoalStore {
    connection: Arc<Mutex<Connection>>,
}

impl SessionGoalStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, GoalStorageError> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
        super::sqlite::validate_database_contract(&connection)
            .map_err(|error| GoalStorageError::Corrupt(error.to_string()))?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        let mode: String =
            connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(GoalStorageError::Corrupt(format!(
                "Goal meter requires WAL mode, SQLite reported {mode}"
            )));
        }
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, GoalStorageError> {
        self.connection
            .lock()
            .map_err(|_| GoalStorageError::Poisoned)
    }

    pub fn get(&self, session_id: &SessionId) -> Result<Option<SessionGoal>, GoalStorageError> {
        let connection = self.lock()?;
        visible_goal(&connection, session_id)
    }

    /// The last committed command before this Goal generation started.
    /// Pausing and resuming the same Goal keep its verification history.
    pub fn created_after_revision(
        &self,
        session_id: &SessionId,
        generation: u64,
    ) -> Result<codepursuit_protocol::Revision, GoalStorageError> {
        let connection = self.lock()?;
        let revision = connection
            .query_row(
                "SELECT created_after_revision FROM session_goals
                 WHERE session_id = ?1 AND generation = ?2",
                params![session_id.as_str(), count_to_i64(generation, "generation")?],
                |row| nonnegative(row.get(0)?, "created_after_revision"),
            )
            .optional()?
            .ok_or_else(|| {
                GoalStorageError::Conflict(
                    "the Goal changed while reading its check history".to_owned(),
                )
            })?;
        Ok(codepursuit_protocol::Revision(revision))
    }

    /// A settlement updates usage and removes its ticket in one commit. Read both
    /// from the same snapshot even when another connection settles a child.
    pub fn get_with_pending(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<(SessionGoal, u64)>, GoalStorageError> {
        let mut connection = self.lock()?;
        let snapshot = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let Some(goal) = visible_goal(&snapshot, session_id)? else {
            return Ok(None);
        };
        #[cfg(test)]
        if let Some(settle) = tests::AFTER_GOAL_READ.take() {
            settle();
        }
        let pending = pending_count(&snapshot, session_id)?;
        snapshot.commit()?;
        Ok(Some((goal, pending)))
    }

    pub fn set(
        &self,
        session_id: &SessionId,
        objective: &str,
        token_budget: Option<u64>,
    ) -> Result<SessionGoal, GoalStorageError> {
        let objective = objective.trim();
        if objective.is_empty() || objective.len() > 8192 {
            return Err(GoalStorageError::Invalid(
                "objective must contain 1..8192 UTF-8 bytes",
            ));
        }
        let budget = encode_optional_count(token_budget)?;
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = pending_count(&transaction, session_id)?;
        if pending != 0 {
            return Err(GoalStorageError::Conflict(
                "wait for in-flight Goal Provider requests to settle before replacing the Goal"
                    .to_owned(),
            ));
        }
        let generation = transaction
            .query_row(
                "SELECT generation FROM session_goals WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(GoalStorageError::Invalid("Goal generation is exhausted"))?;
        transaction.execute(
            "INSERT INTO session_goals(
                 session_id, generation, objective, status, reason, token_budget,
                 known_tokens, unknown_requests, next_request_sequence, accepted_turn_id,
                 created_after_revision
             ) VALUES (?1, ?2, ?3, 'active', NULL, ?4, 0, 0, 0, NULL,
                 (SELECT coalesce(max(next_revision), 0) FROM runtime_commands WHERE session_id = ?1))
             ON CONFLICT(session_id) DO UPDATE SET
                 generation = excluded.generation,
                 created_after_revision = excluded.created_after_revision,
                 objective = excluded.objective,
                 status = excluded.status,
                 reason = NULL,
                 token_budget = excluded.token_budget,
                 known_tokens = 0,
                 unknown_requests = 0,
                 next_request_sequence = 0,
                 accepted_turn_id = NULL",
            params![session_id.as_str(), generation, objective, budget],
        )?;
        transaction.commit()?;
        drop(connection);
        self.get(session_id)?.ok_or_else(|| {
            GoalStorageError::Corrupt("new Session Goal was not readable after commit".to_owned())
        })
    }

    pub fn pause(
        &self,
        session_id: &SessionId,
        reason: &str,
    ) -> Result<Option<SessionGoal>, GoalStorageError> {
        let connection = self.lock()?;
        connection.execute(
            "UPDATE session_goals SET status = 'paused', reason = ?2
             WHERE session_id = ?1 AND status IN ('active', 'paused')",
            params![session_id.as_str(), reason],
        )?;
        drop(connection);
        self.get(session_id)
    }

    pub fn pause_after_background_failure(
        &self,
        session_id: &SessionId,
        reason: &str,
    ) -> Result<Option<SessionGoal>, GoalStorageError> {
        let reason = reason.trim();
        if reason.is_empty() || reason.len() > 8192 {
            return Err(GoalStorageError::Invalid(
                "pause reason must contain 1..8192 UTF-8 bytes",
            ));
        }
        let connection = self.lock()?;
        connection.execute(
            "UPDATE session_goals SET status = 'paused', reason = ?2
             WHERE session_id = ?1 AND status = 'active'",
            params![session_id.as_str(), reason],
        )?;
        drop(connection);
        self.get(session_id)
    }

    pub fn resume(
        &self,
        session_id: &SessionId,
        accepted_turn_id: Option<&TurnId>,
    ) -> Result<SessionGoal, GoalStorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status = transaction
            .query_row(
                "SELECT status FROM session_goals WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| {
                GoalStorageError::Conflict("there is no Session Goal to resume".to_owned())
            })?;
        match GoalStatus::parse(&status)? {
            GoalStatus::Paused
            | GoalStatus::Blocked
            | GoalStatus::BudgetLimited
            | GoalStatus::UsageLimited => {}
            GoalStatus::Active => {
                return Err(GoalStorageError::Conflict(
                    "Session Goal is already active".to_owned(),
                ));
            }
            GoalStatus::Complete => {
                return Err(GoalStorageError::Conflict(
                    "a completed Session Goal cannot be resumed; set a new Goal instead".to_owned(),
                ));
            }
            GoalStatus::Cleared => {
                return Err(GoalStorageError::Conflict(
                    "there is no Session Goal to resume".to_owned(),
                ));
            }
        }
        transaction.execute(
            "UPDATE session_goals SET status = 'active', reason = NULL, accepted_turn_id = ?2
             WHERE session_id = ?1",
            params![session_id.as_str(), accepted_turn_id.map(TurnId::as_str)],
        )?;
        transaction.commit()?;
        drop(connection);
        self.get(session_id)?.ok_or_else(|| {
            GoalStorageError::Corrupt("resumed Session Goal was not readable".to_owned())
        })
    }

    pub fn clear(&self, session_id: &SessionId) -> Result<bool, GoalStorageError> {
        let connection = self.lock()?;
        let changed = connection.execute(
            "UPDATE session_goals SET status = 'cleared', objective = '', reason = NULL,
                 token_budget = NULL
             WHERE session_id = ?1 AND status != 'cleared'",
            [session_id.as_str()],
        )?;
        Ok(changed != 0)
    }

    pub fn set_budget(
        &self,
        session_id: &SessionId,
        token_budget: Option<u64>,
    ) -> Result<SessionGoal, GoalStorageError> {
        let budget = encode_optional_count(token_budget)?;
        let connection = self.lock()?;
        let changed = connection.execute(
            "UPDATE session_goals SET token_budget = ?2
             WHERE session_id = ?1 AND status != 'cleared'",
            params![session_id.as_str(), budget],
        )?;
        if changed == 0 {
            return Err(GoalStorageError::Conflict(
                "there is no Session Goal to edit".to_owned(),
            ));
        }
        drop(connection);
        self.get(session_id)?.ok_or_else(|| {
            GoalStorageError::Corrupt("edited Session Goal was not readable".to_owned())
        })
    }

    pub fn bind_turn(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
    ) -> Result<Option<GoalRequestContext>, GoalStorageError> {
        let connection = self.lock()?;
        let generation = connection
            .query_row(
                "UPDATE session_goals SET accepted_turn_id = ?2
                 WHERE session_id = ?1 AND status = 'active'
                 RETURNING generation",
                params![session_id.as_str(), turn_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        generation.map_or(Ok(None), |generation| {
            Ok(Some(GoalRequestContext {
                generation: decode_count(generation, "generation")?,
                accepted_turn_id: Some(turn_id.clone()),
            }))
        })
    }

    pub fn request_context(
        &self,
        session_id: &SessionId,
        turn_id: Option<&TurnId>,
    ) -> Result<Option<GoalRequestContext>, GoalStorageError> {
        let connection = self.lock()?;
        let Some(goal) = load_goal(&connection, session_id)? else {
            return Ok(None);
        };
        let same_turn = goal
            .accepted_turn_id
            .as_ref()
            .is_some_and(|accepted| turn_id.is_some_and(|current| current == accepted));
        Ok(
            (goal.status == GoalStatus::Active || same_turn).then_some(GoalRequestContext {
                generation: goal.generation,
                accepted_turn_id: goal.accepted_turn_id,
            }),
        )
    }

    /// Check continuation eligibility without reserving usage or changing Goal state.
    pub fn check_request(
        &self,
        session_id: &SessionId,
        context: &GoalRequestContext,
        scope: GoalRequestScope,
    ) -> Result<(), GoalStorageError> {
        let connection = self.lock()?;
        let goal = load_goal(&connection, session_id)?.ok_or_else(|| {
            GoalStorageError::Conflict(GoalDispatchDenial::Stale.message().to_owned())
        })?;
        let denial = match request_denial(&goal, context, scope) {
            Some(denial) => Some(denial),
            None if scope == GoalRequestScope::ParentModel
                && coding_unresolved(&connection, session_id)? =>
            {
                Some(GoalDispatchDenial::BackgroundCodingUnresolved)
            }
            None => None,
        };
        let Some(denial) = denial else {
            return Ok(());
        };
        let message = match denial {
            GoalDispatchDenial::Budget => {
                "Session Goal token budget reached; raise or remove the budget, then answer again"
            }
            GoalDispatchDenial::UsageUnknown => {
                "Session Goal has unknown Provider usage; remove the budget before answering if you want to continue with unknown usage"
            }
            GoalDispatchDenial::Stopped => match goal.status {
                GoalStatus::Paused => "Session Goal is paused; resume it before answering",
                GoalStatus::BudgetLimited => {
                    "Session Goal is budget limited; raise or remove the budget, then resume before answering"
                }
                GoalStatus::UsageLimited => {
                    "Session Goal is usage limited; remove the budget and resume if you want to continue with unknown usage"
                }
                GoalStatus::Cleared => {
                    "Session Goal is stopped because it was cleared; interrupt this Turn before starting new work"
                }
                _ => denial.message(),
            },
            GoalDispatchDenial::Stale | GoalDispatchDenial::BackgroundCodingUnresolved => {
                denial.message()
            }
        };
        Err(GoalStorageError::Conflict(message.to_owned()))
    }

    /// Check a successor request without reserving a request, recording any applicable Goal limit.
    pub fn check_successor_request(
        &self,
        session_id: &SessionId,
        context: &GoalRequestContext,
        scope: GoalRequestScope,
    ) -> Result<Option<GoalDispatchDenial>, GoalStorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(goal) = load_goal(&transaction, session_id)? else {
            return Ok(Some(GoalDispatchDenial::Stale));
        };
        let denial = match request_denial(&goal, context, scope) {
            Some(denial) => Some(denial),
            None if scope == GoalRequestScope::ParentModel
                && coding_unresolved(&transaction, session_id)? =>
            {
                Some(GoalDispatchDenial::BackgroundCodingUnresolved)
            }
            None => None,
        };
        if let Some(ref denial) = denial {
            apply_request_denial(transaction, session_id, denial)?;
        }
        Ok(denial)
    }

    /// Check whether a new automatic Goal Turn can start without reserving a request.
    pub fn check_automatic_turn(
        &self,
        session_id: &SessionId,
        context: &GoalRequestContext,
    ) -> Result<Option<GoalDispatchDenial>, GoalStorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(goal) = load_goal(&transaction, session_id)? else {
            return Ok(Some(GoalDispatchDenial::Stale));
        };
        let denial = match request_denial(&goal, context, GoalRequestScope::ParentModel) {
            Some(GoalDispatchDenial::Stale) => Some(GoalDispatchDenial::Stale),
            _ if goal.status != GoalStatus::Active => Some(GoalDispatchDenial::Stopped),
            None if coding_unresolved(&transaction, session_id)? => {
                Some(GoalDispatchDenial::BackgroundCodingUnresolved)
            }
            denial => denial,
        };
        if let Some(ref denial) = denial {
            apply_request_denial(transaction, session_id, denial)?;
        }
        Ok(denial)
    }

    pub fn begin_request(
        &self,
        session_id: &SessionId,
        context: &GoalRequestContext,
        attempt_id: &ModelAttemptId,
        scope: GoalRequestScope,
    ) -> Result<GoalDispatchStart, GoalStorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(goal) = load_goal(&transaction, session_id)? else {
            return Ok(GoalDispatchStart::Denied(GoalDispatchDenial::Stale));
        };
        if let Some(denial) = request_denial(&goal, context, scope) {
            apply_request_denial(transaction, session_id, &denial)?;
            return Ok(GoalDispatchStart::Denied(denial));
        }
        if scope == GoalRequestScope::ParentModel && coding_unresolved(&transaction, session_id)? {
            return Ok(GoalDispatchStart::Denied(
                GoalDispatchDenial::BackgroundCodingUnresolved,
            ));
        }
        let sequence = transaction.query_row(
            "SELECT next_request_sequence + 1 FROM session_goals
             WHERE session_id = ?1 AND generation = ?2",
            params![
                session_id.as_str(),
                count_to_i64(context.generation, "generation")?
            ],
            |row| row.get::<_, i64>(0),
        )?;
        transaction.execute(
            "UPDATE session_goals SET next_request_sequence = ?3
             WHERE session_id = ?1 AND generation = ?2",
            params![
                session_id.as_str(),
                count_to_i64(context.generation, "generation")?,
                sequence
            ],
        )?;
        transaction.execute(
            "INSERT INTO goal_pending_requests(
                 session_id, generation, request_sequence, attempt_id, scope
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id.as_str(),
                count_to_i64(context.generation, "generation")?,
                sequence,
                attempt_id.as_str(),
                scope.as_str(),
            ],
        )?;
        transaction.commit()?;
        Ok(GoalDispatchStart::Allowed(GoalRequestTicket {
            generation: context.generation,
            sequence: decode_count(sequence, "request sequence")?,
            attempt_id: attempt_id.clone(),
        }))
    }

    /// Settle an actual dispatch. `usage_tokens` is absent unless the matching attempt
    /// returned ProviderReported + Final input and output counters.
    pub fn settle(
        &self,
        session_id: &SessionId,
        ticket: &GoalRequestTicket,
        usage_tokens: Option<u64>,
    ) -> Result<bool, GoalStorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = transaction.execute(
            "DELETE FROM goal_pending_requests
             WHERE session_id = ?1 AND generation = ?2 AND request_sequence = ?3 AND attempt_id = ?4",
            params![
                session_id.as_str(),
                count_to_i64(ticket.generation, "generation")?,
                count_to_i64(ticket.sequence, "request sequence")?,
                ticket.attempt_id.as_str(),
            ],
        )?;
        if removed == 0 {
            transaction.commit()?;
            return Ok(false);
        }
        if let Some(tokens) = usage_tokens.and_then(|tokens| i64::try_from(tokens).ok()) {
            let updated = transaction.execute(
                "UPDATE session_goals SET known_tokens = known_tokens + ?3
                 WHERE session_id = ?1 AND generation = ?2
                   AND known_tokens <= 9223372036854775807 - ?3",
                params![
                    session_id.as_str(),
                    count_to_i64(ticket.generation, "generation")?,
                    tokens,
                ],
            )?;
            if updated == 0 {
                increment_unknown(&transaction, session_id, ticket.generation)?;
            }
        } else {
            increment_unknown(&transaction, session_id, ticket.generation)?;
        }
        transaction.commit()?;
        Ok(true)
    }

    /// An explicit ProviderDispatchNotStarted is zero usage and closes its pending row.
    pub fn settle_not_started(
        &self,
        session_id: &SessionId,
        ticket: &GoalRequestTicket,
    ) -> Result<bool, GoalStorageError> {
        let connection = self.lock()?;
        let removed = connection.execute(
            "DELETE FROM goal_pending_requests
             WHERE session_id = ?1 AND generation = ?2 AND request_sequence = ?3 AND attempt_id = ?4",
            params![
                session_id.as_str(),
                count_to_i64(ticket.generation, "generation")?,
                count_to_i64(ticket.sequence, "request sequence")?,
                ticket.attempt_id.as_str(),
            ],
        )?;
        Ok(removed != 0)
    }

    pub fn report(
        &self,
        session_id: &SessionId,
        context: &GoalRequestContext,
        turn_id: &TurnId,
        status: GoalStatus,
        reason: &str,
    ) -> Result<GoalReportResult, GoalStorageError> {
        if !matches!(status, GoalStatus::Complete | GoalStatus::Blocked) {
            return Err(GoalStorageError::Invalid(
                "model reports can only set complete or blocked",
            ));
        }
        let reason = reason.trim();
        if reason.is_empty() || reason.len() > 8192 {
            return Err(GoalStorageError::Invalid(
                "report reason must contain 1..8192 UTF-8 bytes",
            ));
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(goal) = load_goal(&transaction, session_id)? else {
            return Err(GoalStorageError::Conflict(
                "there is no current Session Goal".to_owned(),
            ));
        };
        if goal.generation != context.generation
            || goal.status != GoalStatus::Active
            || goal.accepted_turn_id.as_ref() != Some(turn_id)
            || context.accepted_turn_id.as_ref() != Some(turn_id)
        {
            return Err(GoalStorageError::Conflict(
                "report is not bound to this active Goal Turn".to_owned(),
            ));
        }
        if status == GoalStatus::Complete {
            let (live, unknown) = background_counts(&transaction, session_id)?;
            if live > 0 || unknown > 0 {
                transaction.commit()?;
                return Ok(GoalReportResult::RefusedBackground { live, unknown });
            }
            if let Some(super::sqlite::BackgroundCodingDispatchBarrier::RootPending {
                child_session_id,
                lifetime,
            }) = super::sqlite::coding_tasks::coding_dispatch_barrier(
                &transaction,
                session_id.as_str(),
            )
            .map_err(|error| GoalStorageError::Corrupt(error.to_string()))?
            {
                transaction.commit()?;
                return Ok(GoalReportResult::RefusedBackgroundCodingRoot {
                    child_session_id,
                    lifetime,
                });
            }
        }
        transaction.execute(
            "UPDATE session_goals SET status = ?3, reason = ?4
             WHERE session_id = ?1 AND generation = ?2 AND status = 'active'
               AND accepted_turn_id = ?5",
            params![
                session_id.as_str(),
                count_to_i64(context.generation, "generation")?,
                status.as_str(),
                reason,
                turn_id.as_str(),
            ],
        )?;
        transaction.commit()?;
        drop(connection);
        self.get(session_id)?
            .map(GoalReportResult::Recorded)
            .ok_or_else(|| {
                GoalStorageError::Corrupt("reported Session Goal was not readable".to_owned())
            })
    }

    /// Convert abandoned requests to unknown once and disarm active Goals on owner reopen.
    pub fn recover_on_open(&self, session_id: &SessionId) -> Result<(), GoalStorageError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = pending_count(&transaction, session_id)?;
        if pending > 0 {
            transaction.execute(
                "UPDATE session_goals SET unknown_requests = unknown_requests + ?2
                 WHERE session_id = ?1",
                params![
                    session_id.as_str(),
                    count_to_i64(pending, "pending requests")?
                ],
            )?;
            transaction.execute(
                "DELETE FROM goal_pending_requests WHERE session_id = ?1",
                [session_id.as_str()],
            )?;
        }
        transaction.execute(
            "UPDATE session_goals SET status = 'paused',
                 reason = 'Session reopened; resume explicitly to continue'
             WHERE session_id = ?1 AND status = 'active'",
            [session_id.as_str()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn pending_count_for(&self, session_id: &SessionId) -> Result<u64, GoalStorageError> {
        let connection = self.lock()?;
        pending_count(&connection, session_id)
    }

    pub fn background_counts_for(
        &self,
        session_id: &SessionId,
    ) -> Result<(u64, u64), GoalStorageError> {
        let connection = self.lock()?;
        background_counts(&connection, session_id)
    }
}

fn request_denial(
    goal: &SessionGoal,
    context: &GoalRequestContext,
    scope: GoalRequestScope,
) -> Option<GoalDispatchDenial> {
    if goal.generation != context.generation {
        return Some(GoalDispatchDenial::Stale);
    }
    let bound_same_turn =
        context.accepted_turn_id.is_some() && context.accepted_turn_id == goal.accepted_turn_id;
    let allowed_lifecycle = match goal.status {
        GoalStatus::Active => true,
        GoalStatus::Complete | GoalStatus::Blocked => {
            bound_same_turn
                && matches!(
                    scope,
                    GoalRequestScope::ParentModel | GoalRequestScope::Compaction
                )
        }
        GoalStatus::Paused
        | GoalStatus::BudgetLimited
        | GoalStatus::UsageLimited
        | GoalStatus::Cleared => false,
    };
    if !allowed_lifecycle {
        return Some(GoalDispatchDenial::Stopped);
    }
    if goal
        .token_budget
        .is_some_and(|budget| goal.known_tokens >= budget)
    {
        return Some(GoalDispatchDenial::Budget);
    }
    if goal.token_budget.is_some() && goal.unknown_requests > 0 {
        return Some(GoalDispatchDenial::UsageUnknown);
    }
    None
}

fn apply_request_denial(
    transaction: Transaction<'_>,
    session_id: &SessionId,
    denial: &GoalDispatchDenial,
) -> Result<(), GoalStorageError> {
    let (status, reason) = match denial {
        GoalDispatchDenial::Budget => (
            GoalStatus::BudgetLimited,
            "known Provider token usage reached the configured budget",
        ),
        GoalDispatchDenial::UsageUnknown => (
            GoalStatus::UsageLimited,
            "one or more dispatched Provider requests have unknown usage",
        ),
        GoalDispatchDenial::Stopped
        | GoalDispatchDenial::Stale
        | GoalDispatchDenial::BackgroundCodingUnresolved => return Ok(()),
    };
    set_limited_in_transaction(&transaction, session_id, status, reason)?;
    transaction.commit()?;
    Ok(())
}

fn set_limited_in_transaction(
    transaction: &Transaction<'_>,
    session_id: &SessionId,
    status: GoalStatus,
    reason: &str,
) -> Result<(), GoalStorageError> {
    transaction.execute(
        "UPDATE session_goals SET status = ?2, reason = ?3
         WHERE session_id = ?1 AND status = 'active'",
        params![session_id.as_str(), status.as_str(), reason],
    )?;
    Ok(())
}

fn increment_unknown(
    transaction: &Transaction<'_>,
    session_id: &SessionId,
    generation: u64,
) -> Result<(), GoalStorageError> {
    transaction.execute(
        "UPDATE session_goals SET unknown_requests = unknown_requests + 1
         WHERE session_id = ?1 AND generation = ?2
           AND unknown_requests < 9223372036854775807",
        params![session_id.as_str(), count_to_i64(generation, "generation")?],
    )?;
    Ok(())
}

fn pending_count(connection: &Connection, session_id: &SessionId) -> Result<u64, GoalStorageError> {
    let count = connection.query_row(
        "SELECT COUNT(*) FROM goal_pending_requests WHERE session_id = ?1",
        [session_id.as_str()],
        |row| row.get(0),
    )?;
    decode_count(count, "pending requests")
}

fn background_counts(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<(u64, u64), GoalStorageError> {
    let counts = connection.query_row(
        "SELECT
            (SELECT COUNT(*) FROM background_process_tasks
             WHERE session_id = ?1 AND state IN ('starting', 'running', 'stop_requested')) +
            (SELECT COUNT(*) FROM background_research_tasks
             WHERE session_id = ?1 AND state IN ('running', 'stop_requested')),
         (SELECT COUNT(*) FROM background_process_tasks
             WHERE session_id = ?1 AND state = 'outcome_unknown') +
            (SELECT COUNT(*) FROM background_research_tasks
             WHERE session_id = ?1 AND state = 'outcome_unknown')",
        [session_id.as_str()],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    // Match the partial-index predicate exactly so retained task history is not scanned.
    let coding = connection.query_row(
        "SELECT COUNT(CASE WHEN state != 'outcome_unknown' THEN 1 END),
                COUNT(CASE WHEN state = 'outcome_unknown' THEN 1 END)
         FROM background_coding_tasks WHERE session_id = ?1
         AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')",
        [session_id.as_str()],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    Ok((
        decode_count(counts.0, "live background tasks")?
            + decode_count(coding.0, "live coding tasks")?,
        decode_count(counts.1, "unknown background tasks")?
            + decode_count(coding.1, "unknown coding tasks")?,
    ))
}

fn coding_unresolved(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<bool, GoalStorageError> {
    super::sqlite::coding_tasks::coding_dispatch_barrier(connection, session_id.as_str())
        .map(|barrier| barrier.is_some())
        .map_err(|error| GoalStorageError::Corrupt(error.to_string()))
}

fn visible_goal(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionGoal>, GoalStorageError> {
    Ok(load_goal(connection, session_id)?.filter(|goal| goal.status != GoalStatus::Cleared))
}

fn load_goal(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionGoal>, GoalStorageError> {
    let goal = connection
        .query_row(
            "SELECT generation, objective, status, reason, token_budget, known_tokens,
                    unknown_requests, accepted_turn_id
             FROM session_goals WHERE session_id = ?1",
            [session_id.as_str()],
            decode_goal,
        )
        .optional()?;
    Ok(goal)
}

fn decode_goal(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionGoal> {
    let generation = row.get::<_, i64>(0)?;
    let status = row.get::<_, String>(2)?;
    let token_budget = row.get::<_, Option<i64>>(4)?;
    let accepted_turn_id = row
        .get::<_, Option<String>>(7)?
        .map(TurnId::new)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(SessionGoal {
        generation: nonnegative(generation, "generation")?,
        objective: row.get(1)?,
        status: GoalStatus::parse(&status).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        reason: row.get(3)?,
        token_budget: token_budget
            .map(|value| nonnegative(value, "token budget"))
            .transpose()?,
        known_tokens: nonnegative(row.get(5)?, "known tokens")?,
        unknown_requests: nonnegative(row.get(6)?, "unknown requests")?,
        accepted_turn_id,
    })
}

fn nonnegative(value: i64, field: &'static str) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(GoalStorageError::Corrupt(format!("negative {field}"))),
        )
    })
}

fn decode_count(value: i64, field: &'static str) -> Result<u64, GoalStorageError> {
    u64::try_from(value).map_err(|_| GoalStorageError::Corrupt(format!("negative {field}")))
}

fn count_to_i64(value: u64, field: &'static str) -> Result<i64, GoalStorageError> {
    i64::try_from(value).map_err(|_| {
        GoalStorageError::Invalid(match field {
            "token budget" => "token budget exceeds SQLite integer range",
            "generation" => "Goal generation is exhausted",
            "request sequence" => "Goal request sequence is exhausted",
            _ => "Goal count exceeds SQLite integer range",
        })
    })
}

fn encode_optional_count(value: Option<u64>) -> Result<Option<i64>, GoalStorageError> {
    value
        .map(|value| {
            if value == 0 {
                return Err(GoalStorageError::Invalid("token budget must be positive"));
            }
            count_to_i64(value, "token budget")
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqliteRuntimeJournal;

    thread_local! {
        pub(super) static AFTER_GOAL_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    fn store(label: &str) -> (tempfile::TempDir, SessionId, SessionGoalStore) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{label}.db"));
        let session_id = SessionId::new(format!("goal-{label}")).unwrap();
        drop(SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap());
        let store = SessionGoalStore::open(path).unwrap();
        (directory, session_id, store)
    }

    fn attempt(label: &str) -> ModelAttemptId {
        ModelAttemptId::new(label).unwrap()
    }

    fn request_sequence(store: &SessionGoalStore, session_id: &SessionId) -> i64 {
        store
            .lock()
            .unwrap()
            .query_row(
                "SELECT next_request_sequence FROM session_goals WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn settle_parent_request(
        store: &SessionGoalStore,
        session_id: &SessionId,
        context: &GoalRequestContext,
        label: &str,
        usage: Option<u64>,
    ) {
        let GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                session_id,
                context,
                &attempt(label),
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("the initial parent request should be allowed")
        };
        assert!(store.settle(session_id, &ticket, usage).unwrap());
    }

    #[test]
    fn retry_check_reads_latest_without_reserving_and_begin_rechecks() {
        let (directory, session_id, store) = store("retry-latest");
        store.set(&session_id, "finish", Some(100)).unwrap();
        let turn_id = TurnId::new("retry-latest-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        settle_parent_request(&store, &session_id, &context, "retry-first", Some(12));
        let other = SessionGoalStore::open(directory.path().join("retry-latest.db")).unwrap();

        assert_eq!(
            other
                .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
                .unwrap(),
            None
        );
        assert_eq!(other.pending_count_for(&session_id).unwrap(), 0);
        assert_eq!(request_sequence(&other, &session_id), 1);

        store.pause(&session_id, "paused elsewhere").unwrap();
        assert_eq!(
            other
                .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
                .unwrap(),
            Some(GoalDispatchDenial::Stopped)
        );
        store.resume(&session_id, Some(&turn_id)).unwrap();
        assert_eq!(
            other
                .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
                .unwrap(),
            None
        );
        store.set_budget(&session_id, Some(12)).unwrap();
        assert_eq!(
            other
                .begin_request(
                    &session_id,
                    &context,
                    &attempt("retry-late-gate"),
                    GoalRequestScope::ParentModel,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Budget)
        );
        assert_eq!(
            store.get(&session_id).unwrap().unwrap().status,
            GoalStatus::BudgetLimited
        );
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        assert_eq!(request_sequence(&store, &session_id), 1);
    }

    #[test]
    fn retry_check_persists_budget_and_unknown_denials() {
        for (label, usage, denial, status, reason) in [
            (
                "retry-budget",
                Some(157),
                GoalDispatchDenial::Budget,
                GoalStatus::BudgetLimited,
                "known Provider token usage reached the configured budget",
            ),
            (
                "retry-unknown",
                None,
                GoalDispatchDenial::UsageUnknown,
                GoalStatus::UsageLimited,
                "one or more dispatched Provider requests have unknown usage",
            ),
        ] {
            let (directory, session_id, store) = store(label);
            store.set(&session_id, "finish", Some(100)).unwrap();
            let turn_id = TurnId::new(format!("{label}-turn")).unwrap();
            let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
            settle_parent_request(&store, &session_id, &context, label, usage);
            let mut expected = store.get(&session_id).unwrap().unwrap();
            expected.status = status;
            expected.reason = Some(reason.to_owned());

            let other =
                SessionGoalStore::open(directory.path().join(format!("{label}.db"))).unwrap();
            assert_eq!(
                other
                    .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
                    .unwrap(),
                Some(denial)
            );
            drop(other);
            let reopened =
                SessionGoalStore::open(directory.path().join(format!("{label}.db"))).unwrap();
            assert_eq!(reopened.get(&session_id).unwrap(), Some(expected));
            assert_eq!(reopened.pending_count_for(&session_id).unwrap(), 0);
            assert_eq!(request_sequence(&reopened, &session_id), 1);
        }
    }

    #[test]
    fn retry_check_rejects_stale_and_paused_without_reserving() {
        let (_directory, session_id, store) = store("retry-stopped");
        let absent = GoalRequestContext {
            generation: 1,
            accepted_turn_id: None,
        };
        assert_eq!(
            store
                .check_successor_request(&session_id, &absent, GoalRequestScope::ParentModel)
                .unwrap(),
            Some(GoalDispatchDenial::Stale)
        );

        store.set(&session_id, "old", None).unwrap();
        let turn_id = TurnId::new("retry-stopped-turn").unwrap();
        let old = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        store.set(&session_id, "new", None).unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        let paused = store.pause(&session_id, "paused").unwrap().unwrap();
        assert_eq!(
            store
                .check_successor_request(&session_id, &old, GoalRequestScope::ParentModel)
                .unwrap(),
            Some(GoalDispatchDenial::Stale)
        );
        assert_eq!(
            store
                .check_successor_request(&session_id, &context, GoalRequestScope::CodingChild)
                .unwrap(),
            Some(GoalDispatchDenial::Stopped)
        );
        assert_eq!(store.get(&session_id).unwrap(), Some(paused));
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        assert_eq!(request_sequence(&store, &session_id), 0);
    }

    #[test]
    fn retry_check_preserves_terminal_goal_scope_and_limit_semantics() {
        for status in [GoalStatus::Complete, GoalStatus::Blocked] {
            let (_directory, session_id, store) = store(status.as_str());
            store.set(&session_id, "finish", Some(100)).unwrap();
            let turn_id = TurnId::new(format!("retry-{}-turn", status.as_str())).unwrap();
            let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
            settle_parent_request(
                &store,
                &session_id,
                &context,
                "retry-terminal-first",
                Some(7),
            );
            let GoalReportResult::Recorded(reported) = store
                .report(&session_id, &context, &turn_id, status, "reported")
                .unwrap()
            else {
                panic!("the Goal report should be accepted")
            };

            for scope in [GoalRequestScope::ParentModel, GoalRequestScope::Compaction] {
                assert_eq!(
                    store
                        .check_successor_request(&session_id, &context, scope)
                        .unwrap(),
                    None
                );
            }
            for scope in [
                GoalRequestScope::PermissionReview,
                GoalRequestScope::ResearchChild,
                GoalRequestScope::CodingChild,
            ] {
                assert_eq!(
                    store
                        .check_successor_request(&session_id, &context, scope)
                        .unwrap(),
                    Some(GoalDispatchDenial::Stopped)
                );
            }
            let other_turn = GoalRequestContext {
                generation: context.generation,
                accepted_turn_id: Some(TurnId::new("retry-other-turn").unwrap()),
            };
            assert_eq!(
                store
                    .check_successor_request(
                        &session_id,
                        &other_turn,
                        GoalRequestScope::ParentModel
                    )
                    .unwrap(),
                Some(GoalDispatchDenial::Stopped)
            );
            assert_eq!(
                store.check_automatic_turn(&session_id, &context).unwrap(),
                Some(GoalDispatchDenial::Stopped)
            );
            assert_eq!(store.get(&session_id).unwrap(), Some(reported));
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
            assert_eq!(request_sequence(&store, &session_id), 1);

            settle_parent_request(
                &store,
                &session_id,
                &context,
                "retry-terminal-unknown",
                None,
            );
            let unknown = store.get(&session_id).unwrap().unwrap();
            assert_eq!(
                store
                    .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
                    .unwrap(),
                Some(GoalDispatchDenial::UsageUnknown)
            );
            assert_eq!(store.get(&session_id).unwrap(), Some(unknown));
            let budgeted = store.set_budget(&session_id, Some(7)).unwrap();
            assert_eq!(
                store
                    .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
                    .unwrap(),
                Some(GoalDispatchDenial::Budget)
            );
            assert_eq!(store.get(&session_id).unwrap(), Some(budgeted));
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
            assert_eq!(request_sequence(&store, &session_id), 2);
        }
    }

    #[test]
    fn retry_check_propagates_limit_write_failure() {
        let (_directory, session_id, store) = store("retry-limit-write-failure");
        store.set(&session_id, "finish", Some(100)).unwrap();
        let turn_id = TurnId::new("retry-limit-write-failure-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        settle_parent_request(
            &store,
            &session_id,
            &context,
            "retry-limit-first",
            Some(157),
        );
        let before = store.get(&session_id).unwrap();
        store
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_retry_limit BEFORE UPDATE OF status ON session_goals
                 WHEN NEW.status = 'budget_limited'
                 BEGIN SELECT RAISE(ABORT, 'injected retry limit failure'); END;",
            )
            .unwrap();
        let error = store
            .check_successor_request(&session_id, &context, GoalRequestScope::ParentModel)
            .unwrap_err();
        assert!(
            matches!(error, GoalStorageError::Sqlite(message) if message.contains("injected retry limit failure"))
        );
        assert_eq!(store.get(&session_id).unwrap(), before);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        assert_eq!(request_sequence(&store, &session_id), 1);
    }

    #[test]
    fn automatic_turn_allows_without_changing_meter_or_sequence() {
        let (_directory, session_id, store) = store("automatic-allowed");
        store
            .set(&session_id, "finish the task", Some(100))
            .unwrap();
        let turn_id = TurnId::new("automatic-allowed-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        settle_parent_request(&store, &session_id, &context, "allowed-first", Some(12));
        let before = store.get(&session_id).unwrap().unwrap();

        assert_eq!(
            store.check_automatic_turn(&session_id, &context).unwrap(),
            None
        );
        assert_eq!(store.get(&session_id).unwrap(), Some(before));
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        assert_eq!(request_sequence(&store, &session_id), 1);

        let GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                &session_id,
                &context,
                &attempt("allowed-next"),
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("a later request should still be allowed")
        };
        assert_eq!(ticket.sequence, 2);
        assert!(store.settle_not_started(&session_id, &ticket).unwrap());
    }

    #[test]
    fn automatic_turn_commits_existing_budget_and_usage_limit_reasons() {
        for (label, usage, denial, status, reason) in [
            (
                "automatic-budget",
                Some(157),
                GoalDispatchDenial::Budget,
                GoalStatus::BudgetLimited,
                "known Provider token usage reached the configured budget",
            ),
            (
                "automatic-unknown",
                None,
                GoalDispatchDenial::UsageUnknown,
                GoalStatus::UsageLimited,
                "one or more dispatched Provider requests have unknown usage",
            ),
        ] {
            let (directory, session_id, store) = store(label);
            store
                .set(&session_id, "finish the task", Some(100))
                .unwrap();
            let turn_id = TurnId::new(format!("{label}-turn")).unwrap();
            let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
            settle_parent_request(&store, &session_id, &context, label, usage);
            let mut expected = store.get(&session_id).unwrap().unwrap();
            assert_eq!(expected.known_tokens, usage.unwrap_or(0));
            assert_eq!(
                expected.unknown_requests,
                if usage.is_none() { 1 } else { 0 }
            );
            expected.status = status;
            expected.reason = Some(reason.to_owned());

            assert_eq!(
                store.check_automatic_turn(&session_id, &context).unwrap(),
                Some(denial.clone())
            );
            let reopened =
                SessionGoalStore::open(directory.path().join(format!("{label}.db"))).unwrap();
            assert_eq!(reopened.get(&session_id).unwrap(), Some(expected.clone()));
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
            assert_eq!(request_sequence(&store, &session_id), 1);
            assert_eq!(
                store.check_automatic_turn(&session_id, &context).unwrap(),
                Some(GoalDispatchDenial::Stopped)
            );
            assert_eq!(store.get(&session_id).unwrap(), Some(expected.clone()));

            store.resume(&session_id, Some(&turn_id)).unwrap();
            assert_eq!(
                store
                    .begin_request(
                        &session_id,
                        &context,
                        &attempt(&format!("{label}-send-gate")),
                        GoalRequestScope::ParentModel,
                    )
                    .unwrap(),
                GoalDispatchStart::Denied(denial)
            );
            assert_eq!(store.get(&session_id).unwrap(), Some(expected));
            assert_eq!(request_sequence(&store, &session_id), 1);
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        }
    }

    #[test]
    fn automatic_turn_rejects_stale_and_inactive_goals_without_writes() {
        let (_directory, session_id, store) = store("automatic-stale");
        let absent_context = GoalRequestContext {
            generation: 1,
            accepted_turn_id: None,
        };
        assert_eq!(
            store
                .check_automatic_turn(&session_id, &absent_context)
                .unwrap(),
            Some(GoalDispatchDenial::Stale)
        );
        assert!(store.get(&session_id).unwrap().is_none());
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);

        store.set(&session_id, "old goal", Some(100)).unwrap();
        let old_turn = TurnId::new("automatic-old-turn").unwrap();
        let old_context = store.bind_turn(&session_id, &old_turn).unwrap().unwrap();
        store
            .set(&session_id, "replacement goal", Some(100))
            .unwrap();
        let current_turn = TurnId::new("automatic-current-turn").unwrap();
        let context = store
            .bind_turn(&session_id, &current_turn)
            .unwrap()
            .unwrap();
        settle_parent_request(&store, &session_id, &context, "stale-current", Some(157));
        let before = store.get(&session_id).unwrap().unwrap();
        assert_eq!(
            store
                .check_automatic_turn(&session_id, &old_context)
                .unwrap(),
            Some(GoalDispatchDenial::Stale)
        );
        assert_eq!(store.get(&session_id).unwrap(), Some(before));
        assert_eq!(request_sequence(&store, &session_id), 1);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);

        let paused = store.pause(&session_id, "paused by user").unwrap().unwrap();
        assert_eq!(
            store
                .check_automatic_turn(&session_id, &old_context)
                .unwrap(),
            Some(GoalDispatchDenial::Stale)
        );
        assert_eq!(
            store.check_automatic_turn(&session_id, &context).unwrap(),
            Some(GoalDispatchDenial::Stopped)
        );
        assert_eq!(store.get(&session_id).unwrap(), Some(paused));
        assert!(store.clear(&session_id).unwrap());
        let cleared = load_goal(&store.lock().unwrap(), &session_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            store.check_automatic_turn(&session_id, &context).unwrap(),
            Some(GoalDispatchDenial::Stopped)
        );
        assert_eq!(
            load_goal(&store.lock().unwrap(), &session_id).unwrap(),
            Some(cleared)
        );
        assert_eq!(request_sequence(&store, &session_id), 1);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);

        for terminal in [GoalStatus::Complete, GoalStatus::Blocked] {
            let (_directory, session_id, store) = self::store(terminal.as_str());
            store
                .set(&session_id, "finish the task", Some(100))
                .unwrap();
            let turn_id = TurnId::new(format!("automatic-{}-turn", terminal.as_str())).unwrap();
            let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
            let GoalReportResult::Recorded(before) = store
                .report(
                    &session_id,
                    &context,
                    &turn_id,
                    terminal,
                    "finished reporting",
                )
                .unwrap()
            else {
                panic!("the terminal report should be accepted")
            };
            assert!(
                store
                    .check_request(&session_id, &context, GoalRequestScope::ParentModel)
                    .is_ok()
            );
            assert_eq!(
                store.check_automatic_turn(&session_id, &context).unwrap(),
                Some(GoalDispatchDenial::Stopped)
            );
            assert_eq!(store.get(&session_id).unwrap(), Some(before));
            assert_eq!(request_sequence(&store, &session_id), 0);
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        }
    }

    #[test]
    fn automatic_turn_reports_limit_update_failure_without_new_request() {
        let (_directory, session_id, store) = store("automatic-update-failure");
        store
            .set(&session_id, "finish the task", Some(100))
            .unwrap();
        let turn_id = TurnId::new("automatic-update-failure-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        settle_parent_request(&store, &session_id, &context, "failure-first", Some(157));
        let before = store.get(&session_id).unwrap().unwrap();
        let expected = {
            let connection = store.lock().unwrap();
            connection
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_goal_limit BEFORE UPDATE OF status ON session_goals
                     WHEN NEW.status = 'budget_limited'
                     BEGIN SELECT RAISE(ABORT, 'injected goal limit failure'); END;",
                )
                .unwrap();
            GoalStorageError::from(
                connection
                    .execute(
                        "UPDATE session_goals SET status = ?2, reason = ?3
                         WHERE session_id = ?1 AND status = 'active'",
                        params![
                            session_id.as_str(),
                            GoalStatus::BudgetLimited.as_str(),
                            "known Provider token usage reached the configured budget",
                        ],
                    )
                    .unwrap_err(),
            )
        };
        assert!(
            matches!(&expected, GoalStorageError::Sqlite(message) if message.contains("injected goal limit failure"))
        );
        assert_eq!(
            store
                .check_automatic_turn(&session_id, &context)
                .unwrap_err(),
            expected
        );
        assert_eq!(store.get(&session_id).unwrap(), Some(before));
        assert_eq!(request_sequence(&store, &session_id), 1);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
    }

    #[test]
    fn goal_and_pending_share_a_snapshot_when_another_connection_settles() {
        let (directory, session_id, reader) = store("goal-snapshot");
        assert_eq!(reader.get_with_pending(&session_id).unwrap(), None);
        reader.set(&session_id, "finish", Some(12)).unwrap();
        let context = reader.request_context(&session_id, None).unwrap().unwrap();
        let GoalDispatchStart::Allowed(child) = reader
            .begin_request(
                &session_id,
                &context,
                &attempt("in-flight-child"),
                GoalRequestScope::CodingChild,
            )
            .unwrap()
        else {
            panic!("the child should start before the budget is reached")
        };
        settle_parent_request(&reader, &session_id, &context, "parent", Some(12));
        let writer = SessionGoalStore::open(directory.path().join("goal-snapshot.db")).unwrap();
        let parent = session_id.clone();
        AFTER_GOAL_READ.set(Some(Box::new(move || {
            assert!(writer.settle(&parent, &child, Some(7)).unwrap());
        })));

        let (before, pending) = reader.get_with_pending(&session_id).unwrap().unwrap();
        assert_eq!((before.known_tokens, pending), (12, 1));
        let (after, pending) = reader.get_with_pending(&session_id).unwrap().unwrap();
        assert_eq!((after.known_tokens, pending), (19, 0));
        assert!(reader.clear(&session_id).unwrap());
        assert_eq!(reader.get_with_pending(&session_id).unwrap(), None);
    }

    #[test]
    fn settlement_is_idempotent_and_budget_gate_uses_durable_total() {
        let (_directory, session_id, store) = store("settlement");
        let initial = store
            .set(&session_id, "finish the bounded task", Some(12))
            .unwrap();
        let turn_id = TurnId::new("goal-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        let GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                &session_id,
                &context,
                &attempt("goal-attempt-1"),
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("first Provider request should start")
        };
        assert!(store.settle(&session_id, &ticket, Some(12)).unwrap());
        assert!(!store.settle(&session_id, &ticket, Some(12)).unwrap());
        let goal = store.get(&session_id).unwrap().unwrap();
        assert_eq!(goal.generation, initial.generation);
        assert_eq!(goal.known_tokens, 12);
        assert_eq!(goal.unknown_requests, 0);
        assert_eq!(
            store
                .begin_request(
                    &session_id,
                    &context,
                    &attempt("goal-attempt-2"),
                    GoalRequestScope::ParentModel,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Budget)
        );
        assert_eq!(
            store.get(&session_id).unwrap().unwrap().status,
            GoalStatus::BudgetLimited
        );
        assert_eq!(goal.token_budget, Some(12));
    }

    #[test]
    fn parallel_children_settle_once_across_budget_denial_reopen_and_resume() {
        for new_budget in [Some(25), None] {
            let (directory, session_id, store) = store("parallel-children");
            store.set(&session_id, "check the fix", Some(12)).unwrap();
            let turn = TurnId::new("parent-turn").unwrap();
            let context = store.bind_turn(&session_id, &turn).unwrap().unwrap();
            let begin = |label, scope| {
                store
                    .begin_request(&session_id, &context, &attempt(label), scope)
                    .unwrap()
            };
            let (GoalDispatchStart::Allowed(research), GoalDispatchStart::Allowed(coding)) =
                std::thread::scope(|scope| {
                    let worker = scope.spawn(|| begin("research", GoalRequestScope::ResearchChild));
                    let coding = begin("coding", GoalRequestScope::CodingChild);
                    (worker.join().unwrap(), coding)
                })
            else {
                panic!("both children should be admitted before either reports usage")
            };
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 2);
            assert_eq!(store.get(&session_id).unwrap().unwrap().known_tokens, 0);
            assert!(store.settle(&session_id, &research, Some(12)).unwrap());
            assert_eq!(
                begin("blocked-parent", GoalRequestScope::ParentModel),
                GoalDispatchStart::Denied(GoalDispatchDenial::Budget)
            );
            assert_eq!(request_sequence(&store, &session_id), 2);
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 1);
            let limited = store.get(&session_id).unwrap().unwrap();
            assert_eq!(limited.status, GoalStatus::BudgetLimited);
            assert_eq!(limited.known_tokens, 12);
            assert_eq!(limited.unknown_requests, 0);

            assert!(store.settle(&session_id, &coding, Some(7)).unwrap());
            assert!(!store.settle(&session_id, &coding, Some(7)).unwrap());
            assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
            let settled = store.get(&session_id).unwrap().unwrap();
            assert_eq!(
                settled,
                SessionGoal {
                    known_tokens: 19,
                    ..limited
                }
            );
            drop(store);

            let reopened =
                SessionGoalStore::open(directory.path().join("parallel-children.db")).unwrap();
            reopened.recover_on_open(&session_id).unwrap();
            assert!(!reopened.settle(&session_id, &coding, Some(7)).unwrap());
            assert_eq!(reopened.get(&session_id).unwrap().unwrap(), settled);
            let edited = reopened.set_budget(&session_id, new_budget).unwrap();
            assert_eq!(edited.status, GoalStatus::BudgetLimited);
            assert_eq!(edited.token_budget, new_budget);
            assert_eq!(
                reopened
                    .check_automatic_turn(&session_id, &context)
                    .unwrap(),
                Some(GoalDispatchDenial::Stopped)
            );
            reopened.resume(&session_id, None).unwrap();
            let resumed = reopened
                .request_context(&session_id, None)
                .unwrap()
                .unwrap();
            settle_parent_request(&reopened, &session_id, &resumed, "resumed", Some(1));
            assert_eq!(request_sequence(&reopened, &session_id), 3);
            assert_eq!(reopened.get(&session_id).unwrap().unwrap().known_tokens, 20);
        }
    }

    #[test]
    fn reopen_converts_pending_once_and_pauses_without_resetting_usage() {
        let (_directory, session_id, store) = store("reopen");
        let initial = store.set(&session_id, "preserve state", Some(100)).unwrap();
        let turn_id = TurnId::new("reopen-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        let GoalDispatchStart::Allowed(known_ticket) = store
            .begin_request(
                &session_id,
                &context,
                &attempt("settled-before-crash"),
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("the first request should be recorded")
        };
        assert!(store.settle(&session_id, &known_ticket, Some(6)).unwrap());
        let GoalDispatchStart::Allowed(_ticket) = store
            .begin_request(
                &session_id,
                &context,
                &attempt("pending-before-crash"),
                GoalRequestScope::Compaction,
            )
            .unwrap()
        else {
            panic!("request should have entered the pending set")
        };
        store.recover_on_open(&session_id).unwrap();
        store.recover_on_open(&session_id).unwrap();
        let goal = store.get(&session_id).unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(goal.generation, initial.generation);
        assert_eq!(goal.accepted_turn_id.as_ref(), Some(&turn_id));
        assert_eq!(goal.unknown_requests, 1);
        assert_eq!(goal.known_tokens, 6);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        assert_eq!(
            store.request_context(&session_id, Some(&turn_id)).unwrap(),
            Some(context)
        );
    }

    #[test]
    fn terminal_reports_meter_parent_final_send_and_reject_new_children() {
        for terminal in [GoalStatus::Complete, GoalStatus::Blocked] {
            let (_directory, session_id, store) = store(terminal.as_str());
            store
                .set(&session_id, "finish and show evidence", Some(100))
                .unwrap();
            let turn_id = TurnId::new(format!("{}-turn", terminal.as_str())).unwrap();
            let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
            let GoalDispatchStart::Allowed(ticket) = store
                .begin_request(
                    &session_id,
                    &context,
                    &attempt(&format!("{}-initial", terminal.as_str())),
                    GoalRequestScope::ParentModel,
                )
                .unwrap()
            else {
                panic!("the initial request should be allowed")
            };
            store.settle(&session_id, &ticket, Some(5)).unwrap();

            let GoalReportResult::Recorded(goal) = store
                .report(
                    &session_id,
                    &context,
                    &turn_id,
                    terminal,
                    "the requested behavior is verified",
                )
                .unwrap()
            else {
                panic!("there is no background work to refuse a terminal report")
            };
            assert_eq!(goal.status, terminal);

            let final_context = store
                .request_context(&session_id, Some(&turn_id))
                .unwrap()
                .expect("the accepted Turn may make a final continuation");
            let GoalDispatchStart::Allowed(final_ticket) = store
                .begin_request(
                    &session_id,
                    &final_context,
                    &attempt(&format!("{}-final", terminal.as_str())),
                    GoalRequestScope::ParentModel,
                )
                .unwrap()
            else {
                panic!("same-Turn final parent response must remain metered and allowed")
            };
            store.settle(&session_id, &final_ticket, Some(7)).unwrap();

            for (suffix, scope) in [
                ("research", GoalRequestScope::ResearchChild),
                ("coding", GoalRequestScope::CodingChild),
                ("review", GoalRequestScope::PermissionReview),
            ] {
                assert_eq!(
                    store
                        .begin_request(
                            &session_id,
                            &final_context,
                            &attempt(&format!("{}-{suffix}", terminal.as_str())),
                            scope,
                        )
                        .unwrap(),
                    GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
                );
            }
            let goal = store.get(&session_id).unwrap().unwrap();
            assert_eq!(goal.status, terminal);
            assert_eq!(goal.known_tokens, 12);
            assert!(
                store
                    .request_context(&session_id, Some(&TurnId::new("next-turn").unwrap()))
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn failure_pause_keeps_only_the_in_flight_parent_meter_binding() {
        let (_directory, session_id, store) = store("background-failure-pause");
        store.set(&session_id, "finish and report", None).unwrap();
        let turn_id = TurnId::new("failure-parent-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        let sent_attempt = attempt("failure-parent-in-flight");
        let GoalDispatchStart::Allowed(sent_ticket) = store
            .begin_request(
                &session_id,
                &context,
                &sent_attempt,
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("the already-sent parent request must be recorded before failure pause");
        };
        store
            .pause_after_background_failure(&session_id, "background work failed")
            .unwrap();
        let same_turn = store
            .request_context(&session_id, Some(&turn_id))
            .unwrap()
            .expect("an in-flight parent response remains bound for metering");
        assert_eq!(
            store
                .begin_request(
                    &session_id,
                    &same_turn,
                    &attempt("failure-parent-next"),
                    GoalRequestScope::ParentModel,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
        );
        assert!(store.settle(&session_id, &sent_ticket, Some(7)).unwrap());
        assert_eq!(
            store
                .begin_request(
                    &session_id,
                    &same_turn,
                    &attempt("failure-child-send"),
                    GoalRequestScope::ResearchChild,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
        );
        assert_eq!(
            store
                .begin_request(
                    &session_id,
                    &same_turn,
                    &attempt("failure-coding-child-send"),
                    GoalRequestScope::CodingChild,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
        );
        assert_eq!(store.get(&session_id).unwrap().unwrap().known_tokens, 7);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        store.pause(&session_id, "user pause").unwrap();
        let paused_context = store
            .request_context(&session_id, Some(&turn_id))
            .unwrap()
            .expect("the paused Goal still owns its accepted Turn");
        assert_eq!(paused_context, context);
        assert_eq!(
            store
                .begin_request(
                    &session_id,
                    &paused_context,
                    &attempt("user-paused-parent-next"),
                    GoalRequestScope::ParentModel,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
        );
        assert!(
            store
                .request_context(&session_id, Some(&TurnId::new("unrelated-turn").unwrap()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn cleared_goal_stops_its_bound_turn_and_settles_the_old_ticket_once() {
        let (_directory, session_id, store) = store("cleared-bound-turn");
        let goal = store
            .set(&session_id, "finish this task", Some(20))
            .unwrap();
        let turn_id = TurnId::new("cleared-bound-turn").unwrap();
        let context = store.bind_turn(&session_id, &turn_id).unwrap().unwrap();
        let GoalDispatchStart::Allowed(ticket) = store
            .begin_request(
                &session_id,
                &context,
                &attempt("cleared-in-flight"),
                GoalRequestScope::ParentModel,
            )
            .unwrap()
        else {
            panic!("the already-dispatched request must have a ticket")
        };

        assert!(store.clear(&session_id).unwrap());
        assert!(store.get(&session_id).unwrap().is_none());
        let cleared_context = store
            .request_context(&session_id, Some(&turn_id))
            .unwrap()
            .expect("the original Turn must still reach the stopped gate");
        assert_eq!(cleared_context, context);
        assert_eq!(
            store
                .begin_request(
                    &session_id,
                    &cleared_context,
                    &attempt("cleared-continuation"),
                    GoalRequestScope::ParentModel,
                )
                .unwrap(),
            GoalDispatchStart::Denied(GoalDispatchDenial::Stopped)
        );
        assert!(
            store
                .request_context(
                    &session_id,
                    Some(&TurnId::new("new-ordinary-turn").unwrap())
                )
                .unwrap()
                .is_none()
        );
        assert!(store.settle(&session_id, &ticket, Some(6)).unwrap());
        assert!(!store.settle(&session_id, &ticket, Some(6)).unwrap());
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        let raw = load_goal(&store.lock().unwrap(), &session_id)
            .unwrap()
            .unwrap();
        assert_eq!(raw.generation, goal.generation);
        assert_eq!(raw.known_tokens, 6);
        assert_eq!(raw.unknown_requests, 0);
    }
}
