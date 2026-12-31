use self::BackupChildPresence::{NotCreated, Required, Uncertain};
use super::research_result::{decode_research_event, open_research_database};
use super::*;
use DeleteChildKind::{Coding, Research};
use codepursuit_core::{ReducerEvent, ToolIntent};
use codepursuit_protocol::{EffectOutcome, ToolResultContent};
use serde_json::Value;
use std::collections::BTreeMap;

/// Stronger evidence from any invocation survives a failed continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackupChildPresence {
    /// The parent recorded a stop before a new child was established.
    NotCreated,
    /// Creation may have taken effect without a durable acknowledgement.
    Uncertain,
    /// A missing database would lose known child history.
    Required,
}

/// One external child of a surviving parent. The caller checks the actual
/// database grant and handles pending deletion candidates separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupChildReference {
    pub parent_session_id: SessionId,
    pub kind: DeleteChildKind,
    pub child_session_id: SessionId,
    pub task_ids: Vec<String>,
    pub presence: BackupChildPresence,
    pub coding_root: Option<BackgroundCodingRootSpec>,
    pub review_turn_id: Option<TurnId>,
}

type Children = BTreeMap<(String, DeleteChildKind, String), BackupChildReference>;

fn child<'a>(
    children: &'a mut Children,
    parent: &SessionId,
    kind: DeleteChildKind,
    id: SessionId,
    presence: BackupChildPresence,
) -> &'a mut BackupChildReference {
    children
        .entry((parent.as_str().to_owned(), kind, id.as_str().to_owned()))
        .and_modify(|r| r.presence = r.presence.max(presence))
        .or_insert_with(|| BackupChildReference {
            parent_session_id: parent.clone(),
            kind,
            child_session_id: id,
            task_ids: Vec::new(),
            presence,
            coding_root: None,
            review_turn_id: None,
        })
}

impl SqliteRuntimeJournal {
    /// Read a saved session's workspace identities without opening the original directories.
    pub fn read_session_workspace_bindings(
        database_path: impl AsRef<Path>,
        session_id: &SessionId,
    ) -> Result<Vec<WorkspaceRootBindingV1>, SqliteJournalError> {
        let connection = open_research_database(database_path.as_ref())?;
        load_workspace_bindings(&connection, session_id)
    }

    /// Read local execution and task facts from one snapshot during offline
    /// backup or restore. Forks inherit history but do not inherit ownership.
    pub fn backup_child_references(
        database_path: impl AsRef<Path>,
    ) -> Result<Vec<BackupChildReference>, SqliteJournalError> {
        let connection = open_research_database(database_path.as_ref())?;
        let snapshot = connection.unchecked_transaction().map_err(map_sqlite)?;
        validate_database_contract(&snapshot)?;
        validate_foreign_keys(&snapshot)?;
        let mut children = Children::new();
        let unstarted = collect_launches(&snapshot, &mut children)?;
        collect_research_tasks(&snapshot, &mut children, &unstarted)?;
        collect_coding_tasks(&snapshot, &mut children)?;
        snapshot.commit().map_err(map_sqlite)?;
        Ok(children.into_values().collect())
    }
}

fn session_id(raw: String) -> Result<SessionId, SqliteJournalError> {
    SessionId::new(raw).map_err(|error| corrupt(error.to_string()))
}

fn json(raw: &str) -> Result<Value, SqliteJournalError> {
    serde_json::from_str(raw).map_err(|error| corrupt(format!("invalid child record: {error}")))
}

fn result_json(result: Option<&ToolResult>) -> Result<Value, SqliteJournalError> {
    match result.map(ToolResult::content) {
        Some(ToolResultContent::Json(raw)) => json(raw),
        _ => Ok(Value::Null),
    }
}

fn ran_child(value: &Value) -> bool {
    ["model_requests", "tool_calls"]
        .iter()
        .any(|key| value[*key].as_u64().is_some_and(|count| count > 0))
}

fn collect_research_tasks(
    connection: &Connection,
    children: &mut Children,
    unstarted: &HashSet<(SessionId, String)>,
) -> Result<(), SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT session_id, child_session_id, task_id, state, terminal_json
             FROM background_research_tasks ORDER BY session_id, child_session_id, rowid",
        )
        .map_err(map_sqlite)?;
    let mut rows = statement.query([]).map_err(map_sqlite)?;
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let parent = session_id(row.get(0).map_err(map_sqlite)?)?;
        let id = session_id(row.get(1).map_err(map_sqlite)?)?;
        let task: String = row.get(2).map_err(map_sqlite)?;
        let state: String = row.get(3).map_err(map_sqlite)?;
        let terminal: Option<String> = row.get(4).map_err(map_sqlite)?;
        let terminal = terminal.as_deref().map(json).transpose()?;
        let presence = if BackgroundResearchTaskState::from_str(&state)?
            == BackgroundResearchTaskState::Completed
            || terminal.as_ref().is_some_and(ran_child)
        {
            Required
        } else if unstarted.contains(&(parent.clone(), task.clone())) {
            NotCreated
        } else {
            // The worker can fail with zero requests on either side of creation.
            Uncertain
        };
        child(children, &parent, Research, id, presence)
            .task_ids
            .push(task);
    }
    Ok(())
}

fn collect_coding_tasks(
    connection: &Connection,
    children: &mut Children,
) -> Result<(), SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT session_id, child_session_id, task_id, start_sequence
             FROM background_coding_tasks ORDER BY session_id, child_session_id, rowid",
        )
        .map_err(map_sqlite)?;
    let mut rows = statement.query([]).map_err(map_sqlite)?;
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let parent = session_id(row.get(0).map_err(map_sqlite)?)?;
        let id = session_id(row.get(1).map_err(map_sqlite)?)?;
        let reference = child(children, &parent, Coding, id, NotCreated);
        if reference.coding_root.is_none() {
            let root = coding_tasks::load_coding_root(
                connection,
                parent.as_str(),
                reference.child_session_id.as_str(),
            )?;
            // Release removes the workspace and preserves the child journal.
            let presence = match root.setup_phase {
                BackgroundCodingSetupPhase::Allocated | BackgroundCodingSetupPhase::Prepared => {
                    NotCreated
                }
                BackgroundCodingSetupPhase::Published => Uncertain,
                BackgroundCodingSetupPhase::ChildBound => Required,
            };
            reference.presence = reference.presence.max(presence);
            reference.coding_root = Some(root.spec);
        }
        if row.get::<_, Option<i64>>(3).map_err(map_sqlite)?.is_some() {
            reference.presence = Required;
        }
        reference.task_ids.push(row.get(2).map_err(map_sqlite)?);
    }
    Ok(())
}

fn collect_launches(
    connection: &Connection,
    children: &mut Children,
) -> Result<HashSet<(SessionId, String)>, SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT session_id, turn_id, payload_json FROM execution_events
             WHERE json_extract(payload_json, '$.kind') IN ('ReviewStarted', 'ReviewOutcomeCommitted')
                OR (json_extract(payload_json, '$.kind') = 'ToolIntentRecorded'
                    AND json_extract(payload_json, '$.payload.intent.normalized_operation')
                        IN ('agent.research', 'agent.coding'))
             ORDER BY session_id, sequence",
        )
        .map_err(map_sqlite)?;
    let mut rows = statement.query([]).map_err(map_sqlite)?;
    // The attempt index scopes each lookup to the original call. An effect
    // can have a durable result before the parent commits the tool outcome.
    let mut phases = connection
        .prepare(
            "SELECT payload_json FROM execution_events
             WHERE session_id = ?1 AND json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL
               AND json_extract(payload_json, '$.payload.attempt_id') = ?2 AND turn_id = ?3
               AND json_extract(payload_json, '$.payload.intent_digest') = ?4
               AND json_extract(payload_json, '$.payload.effect_id') = ?5
               AND json_extract(payload_json, '$.kind') IN
                   ('ToolEffectExecutionStarted', 'ToolEffectOutcomeRecorded')
             ORDER BY sequence",
        )
        .map_err(map_sqlite)?;
    let mut reviews = HashMap::new();
    let mut unstarted = HashSet::new();
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let parent = session_id(row.get(0).map_err(map_sqlite)?)?;
        let payload: String = row.get(2).map_err(map_sqlite)?;
        match decode_research_event(&payload)? {
            ReducerEvent::ReviewStarted { review } => {
                let reference = child(
                    children,
                    &parent,
                    Research,
                    review.child_session_id.clone(),
                    Uncertain,
                );
                // Follow-up reviews share the original grant and its first Turn.
                reference
                    .review_turn_id
                    .get_or_insert(review.turn_id.clone());
                reviews.insert((parent, review.turn_id), review.child_session_id);
            }
            ReducerEvent::ReviewOutcomeCommitted { review } => {
                let id = reviews
                    .remove(&(parent.clone(), review.turn_id))
                    .ok_or_else(|| corrupt("review outcome has no local start"))?;
                let result = result_json(review.result.as_ref())?;
                if review.outcome == EffectOutcome::Applied
                    || ran_child(&result)
                    || result.get("historical_file_coverage").is_some()
                    || result.get("mutable_patch_coverage").is_some()
                {
                    child(children, &parent, Research, id, Required);
                }
            }
            ReducerEvent::ToolIntentRecorded {
                attempt_id, intent, ..
            } => {
                let turn: String = row.get(1).map_err(map_sqlite)?;
                collect_tool(
                    &mut phases,
                    children,
                    &mut unstarted,
                    &parent,
                    &turn,
                    &attempt_id,
                    &intent,
                )?;
            }
            _ => {}
        }
    }
    Ok(unstarted)
}

fn collect_tool(
    phases: &mut rusqlite::Statement<'_>,
    children: &mut Children,
    unstarted: &mut HashSet<(SessionId, String)>,
    parent: &SessionId,
    turn: &str,
    attempt: &ModelAttemptId,
    intent: &ToolIntent,
) -> Result<(), SqliteJournalError> {
    let kind = match intent.normalized_operation() {
        "agent.research" => Research,
        "agent.coding" => Coding,
        _ => return Ok(()),
    };
    let args = json(intent.normalized_arguments())?;
    if let Some(id) = args["child_session_id"].as_str() {
        // Both planners open and verify the original grant before emitting a continuation.
        child(children, parent, kind, session_id(id.to_owned())?, Required);
        return Ok(());
    }
    let background = args["background"] == true;
    if background && kind == Coding {
        return Ok(());
    }
    let mut rows = phases
        .query(params![
            parent.as_str(),
            attempt.as_str(),
            turn,
            intent.digest().as_str(),
            intent.effect().effect_id().as_str()
        ])
        .map_err(map_sqlite)?;
    let mut started = false;
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let raw: String = row.get(0).map_err(map_sqlite)?;
        match decode_research_event(&raw)? {
            ReducerEvent::ToolEffectExecutionStarted { .. } => started = true,
            ReducerEvent::ToolEffectOutcomeRecorded {
                outcome, result, ..
            } => {
                let result = result_json(result.as_ref())?;
                if background {
                    // A failed or cancelled launch never handed this new child to a worker.
                    if matches!(outcome, EffectOutcome::Failed | EffectOutcome::Cancelled)
                        && let Some(task) = result["task_id"].as_str()
                    {
                        unstarted.insert((parent.clone(), task.to_owned()));
                    }
                    return Ok(());
                }
                if let Some(id) = kind.result_id(&result) {
                    let presence = if kind == Coding
                        && result["child_session_created"] == false
                        && outcome == EffectOutcome::Failed
                    {
                        NotCreated
                    } else {
                        Required
                    };
                    child(children, parent, kind, session_id(id.to_owned())?, presence);
                    return Ok(());
                }
                if outcome == EffectOutcome::Applied {
                    return Err(corrupt(
                        "successful foreground child result lacks a Session ID",
                    ));
                }
            }
            _ => {}
        }
    }
    if !background && started {
        // Startup can fail after creating the database but before returning its ID.
        let digest = intent.digest().as_str();
        let id = match kind {
            Research => {
                let bytes = serde_json::to_vec(&(parent.as_str(), attempt.as_str(), digest))
                    .map_err(|error| corrupt(error.to_string()))?;
                format!("research-{:x}", Sha256::digest(bytes))
            }
            Coding => {
                let bytes = format!("{}\0{}\0{digest}", parent.as_str(), attempt.as_str());
                format!(
                    "coding-{}",
                    &format!("{:x}", Sha256::digest(bytes.as_bytes()))[..24]
                )
            }
        };
        child(children, parent, kind, session_id(id)?, Uncertain);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, PlatformFileIdentityV1, ProviderApiSurfaceV1, ProviderEndpointV1,
        ProviderKind, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    };
    use codepursuit_protocol::WorkspaceId;

    #[test]
    fn research_tasks_keep_earlier_history_and_distinguish_zero_request_failures() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("parent.db");
        let mut journal =
            SqliteRuntimeJournal::create(&path, SessionId::new("parent").unwrap()).unwrap();
        use BackgroundResearchTaskState::{Completed, Failed};
        for (task, child, state, count) in [
            ("first", "a", Completed, 0),
            ("again", "a", Failed, 0),
            ("setup", "b", Failed, 0),
            ("provider", "c", Failed, 1),
        ] {
            journal
                .prepare_background_research_task(&BackgroundResearchTaskSpec {
                    task_id: task.into(),
                    child_session_id: format!("research-{}", child.repeat(64)),
                    turn_id: format!("turn-{task}"),
                    attempt_id: format!("attempt-{task}"),
                    tool_call_id: format!("call-{task}"),
                    effect_id: format!("effect-{task}"),
                    intent_digest: format!("digest-{task}"),
                    objective: "inspect files".into(),
                    model: "fixture".into(),
                    effort: None,
                })
                .unwrap();
            let terminal = serde_json::json!({"model_requests": count, "tool_calls": 0});
            journal
                .record_background_research_task_terminal(task, state, &terminal.to_string())
                .unwrap();
        }
        let refs = SqliteRuntimeJournal::backup_child_references(&path).unwrap();
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0].task_ids, ["first", "again"]);
        assert_eq!(refs[0].presence, Required);
        assert_eq!(refs[1].presence, Uncertain);
        assert_eq!(refs[2].presence, Required);
    }

    #[test]
    fn continued_review_retains_the_first_turn_and_only_the_local_owner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("review.db");
        let parent = SessionId::new("parent").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&path, parent.clone()).unwrap();
        let descriptor = SessionDescriptor::new(
            ProviderTargetV1::new(
                ProviderKind::new("fixture").unwrap(),
                ProviderEndpointV1::new("https://fixture.invalid", "/v1", "local").unwrap(),
                AccountProfileIdentity::Anonymous,
                ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
                ProviderModelIdentity::new("fixture-model").unwrap(),
                ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
            ),
            "{}",
        )
        .unwrap();
        journal.bind_session_descriptor(&descriptor).unwrap();
        let workspace = WorkspaceId::new("workspace").unwrap();
        journal
            .bind_workspace_root(&WorkspaceRootBindingV1::new(
                workspace.clone(),
                PlatformFileIdentityV1::new(vec![1]).unwrap(),
            ))
            .unwrap();
        let child = SessionId::new(format!("research-{}", "a".repeat(64))).unwrap();
        for (name, outcome) in [
            ("first", EffectOutcome::Applied),
            ("again", EffectOutcome::Cancelled),
        ] {
            let turn_id = TurnId::new(name).unwrap();
            journal
                .commit_review_started(
                    CommandId::new(format!("start-{name}")).unwrap(),
                    journal.projection().revision(),
                    ReviewStartedPayload {
                        turn_id: turn_id.clone(),
                        workspace_id: workspace.clone(),
                        target: "worktree".into(),
                        task: "review files".into(),
                        scope: "worktree".into(),
                        resolved_base: None,
                        resolved_head: None,
                        branch: None,
                        selected_paths: vec![],
                        child_session_id: child.clone(),
                        provider: "fixture".into(),
                        model: "fixture-model".into(),
                    },
                )
                .unwrap();
            journal
                .commit_review_outcome(
                    CommandId::new(format!("finish-{name}")).unwrap(),
                    journal.projection().revision(),
                    ReviewOutcomeCommittedPayload {
                        turn_id,
                        outcome,
                        result: None,
                    },
                )
                .unwrap();
        }
        journal
            .fork_current(
                SessionId::new("fork").unwrap(),
                journal.projection().revision(),
            )
            .unwrap();
        let refs = SqliteRuntimeJournal::backup_child_references(&path).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].parent_session_id, parent);
        assert_eq!(refs[0].child_session_id, child);
        assert_eq!(refs[0].review_turn_id.as_ref().unwrap().as_str(), "first");
        assert_eq!(refs[0].presence, Required);
    }
}
