use codepursuit_protocol::{EffectId, ModelAttemptId, Revision, SessionId, TurnId};
use codepursuit_storage::{
    BackgroundCodingDispatchBarrier, BackgroundCodingFileIdentity,
    BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat,
    BackgroundCodingRootLifetime, BackgroundCodingRootSpec, BackgroundCodingSetupPhase,
    BackgroundCodingTaskSpec, BackgroundCodingTaskState, DATABASE_SCHEMA_VERSION, DeleteChildKind,
    DeleteChildRef, DeleteUnresolvedKind, GoalDispatchDenial, GoalDispatchStart, GoalReportResult,
    GoalRequestContext, GoalRequestScope, GoalStatus, MAX_BACKGROUND_CODING_TASKS,
    SessionGoalStore, SqliteCommitStage, SqliteJournalError, SqliteRuntimeJournal, backup_database,
    validate_database_backup,
};
use rusqlite::{Connection, params};
use std::path::Path;
use tempfile::TempDir;

fn id(value: &str) -> SessionId {
    SessionId::new(value).unwrap()
}

fn root(child: &str, owner: &str, container: &Path) -> BackgroundCodingRootSpec {
    BackgroundCodingRootSpec {
        child_session_id: child.to_owned(),
        root_owner_task_id: owner.to_owned(),
        base_commit: "a".repeat(40),
        object_format: BackgroundCodingObjectFormat::Sha1,
        materialization_policy: BackgroundCodingMaterializationPolicy {
            autocrlf: "false".into(),
            eol: "lf".into(),
            safecrlf: "false".into(),
            check_roundtrip_encoding: "SHIFT-JIS".into(),
        },
        owner_container_path: container.to_str().unwrap().to_owned(),
        owner_container_identity: BackgroundCodingFileIdentity {
            device: 1,
            inode: 2,
            mode: 0o40700,
            uid: 3,
        },
        workspace_id: "workspace-coding".into(),
        root_identity: BackgroundCodingFileIdentity {
            device: 1,
            inode: 4,
            mode: 0o40700,
            uid: 3,
        },
    }
}

fn task(name: &str, child: &str) -> BackgroundCodingTaskSpec {
    BackgroundCodingTaskSpec {
        task_id: name.into(),
        child_session_id: child.into(),
        turn_id: format!("{name}-turn"),
        attempt_id: format!("{name}-attempt"),
        tool_call_id: format!("{name}-call"),
        effect_id: format!("{name}-effect"),
        intent_digest: format!("{name}-digest"),
        task: "implement".into(),
        acceptance: "tests demonstrate the behavior".into(),
        model: "fixture".into(),
        effort: None,
        child_turn_id: format!("{name}-child-turn"),
        start_command_id: format!("{name}-start"),
        deadline_at_milliseconds: i64::MAX,
    }
}

fn bound(journal: &mut SqliteRuntimeJournal, task_id: &str) {
    for phase in [
        BackgroundCodingSetupPhase::Prepared,
        BackgroundCodingSetupPhase::Published,
        BackgroundCodingSetupPhase::ChildBound,
    ] {
        journal
            .advance_background_coding_root(task_id, phase)
            .unwrap();
    }
    let repeated = journal
        .advance_background_coding_root(task_id, BackgroundCodingSetupPhase::ChildBound)
        .unwrap();
    assert_eq!(repeated.setup_phase, BackgroundCodingSetupPhase::ChildBound);
    assert_eq!(repeated.lifetime, BackgroundCodingRootLifetime::Retained);
}

#[test]
fn task_intent_is_available_before_parent_completion_without_exposing_a_result() {
    use codepursuit_core::{
        EffectRecovery, PlannedEffect, ProviderTerminal, ReducerAction, ReducerCommand,
        SemanticLedgerEntry, ToolIntent, ToolPrincipal, ToolPrincipalKind, ToolProposal,
        TurnInputSource, reduce,
    };
    use codepursuit_protocol::{CommandId, ToolCallId, WorkspaceId};

    fn apply(
        journal: &mut SqliteRuntimeJournal,
        label: &str,
        action: ReducerAction,
        ledger: Vec<SemanticLedgerEntry>,
    ) {
        let revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action,
            },
        )
        .unwrap();
        journal
            .commit(CommandId::new(label).unwrap(), revision, reduction, ledger)
            .unwrap();
    }

    let dir = TempDir::new().unwrap();
    let database = dir.path().join("role-source.db");
    let cas = dir.path().join("cas");
    let mut journal = SqliteRuntimeJournal::create(&database, id("role-parent")).unwrap();
    journal.bind_cas_root(&cas).unwrap();
    let mut spec = task("role-task", "coding-0123456789abcdef01234567");
    let turn = TurnId::new(spec.turn_id.clone()).unwrap();
    let attempt = ModelAttemptId::new(spec.attempt_id.clone()).unwrap();
    let call = ToolCallId::new(spec.tool_call_id.clone()).unwrap();
    let effect = EffectId::new(spec.effect_id.clone()).unwrap();
    let arguments = r#"{"task":"implement","acceptance":"check","coding_role":{"name":"reviewer","source":"personal"}}"#;
    let proposal = ToolProposal::new(call.clone(), "agent.coding", arguments).unwrap();
    let intent = ToolIntent::new(
        call.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::RuntimeSubagent,
            "coding",
            WorkspaceId::new("role-workspace").unwrap(),
        )
        .unwrap(),
        "agent.coding",
        arguments,
        vec!["workspace:isolated-strong:read-write".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            effect.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    spec.intent_digest = intent.digest().as_str().to_owned();
    apply(
        &mut journal,
        "start",
        ReducerAction::StartTurn {
            turn_id: turn.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn.clone(),
            source: TurnInputSource::User,
            input: "/coding-role reviewer implement".to_owned(),
            attachments: Vec::new(),
        }],
    );
    apply(
        &mut journal,
        "attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt.clone(),
        },
        Vec::new(),
    );
    apply(
        &mut journal,
        "response",
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt.clone(),
            continuation_offer: None,
            observation: None,
            assistant_items: Vec::new(),
            proposals: vec![proposal.clone()],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::completed(),
        },
        Vec::new(),
    );
    apply(
        &mut journal,
        "plan",
        ReducerAction::RecordToolIntent {
            attempt_id: attempt.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn,
            attempt_id: attempt.clone(),
            tool_call_id: call,
            proposal,
            intent: intent.clone(),
        }],
    );
    journal
        .prepare_background_coding_task(
            &root(&spec.child_session_id, &spec.task_id, dir.path()),
            &spec,
        )
        .unwrap();
    let store = journal.tool_output_store(&cas).unwrap();
    let before = journal.last_event_sequence();
    assert_eq!(
        journal.background_coding_task(&spec.task_id).unwrap().state,
        BackgroundCodingTaskState::Preparing
    );
    assert_eq!(
        store
            .read_background_coding_task_intent(&spec.task_id)
            .unwrap(),
        intent
    );
    assert!(matches!(
        store.read_coding_invocation(&attempt, &effect),
        Err(SqliteJournalError::CodingInvocationUnavailable { .. })
    ));
    assert_eq!(journal.last_event_sequence(), before);

    let other = SqliteRuntimeJournal::create_in_database(&database, id("other-parent")).unwrap();
    assert!(matches!(
        other
            .tool_output_store(&cas)
            .unwrap()
            .read_background_coding_task_intent(&spec.task_id),
        Err(SqliteJournalError::BackgroundCodingTaskNotFound { .. })
    ));
    let reopened = SqliteRuntimeJournal::open(&database, id("role-parent")).unwrap();
    assert_eq!(
        reopened
            .tool_output_store(&cas)
            .unwrap()
            .read_background_coding_task_intent(&spec.task_id)
            .unwrap(),
        intent
    );
    assert_eq!(reopened.last_event_sequence(), before);
}

#[test]
fn latest_background_coding_task_includes_continuations_cancelled_before_start() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("latest.db");
    let mut parent = SqliteRuntimeJournal::create(&path, id("parent")).unwrap();
    let child = "coding-aaaaaaaaaaaaaaaaaaaaaaaa";
    let original = root(child, "first", dir.path());
    parent
        .prepare_background_coding_task(&original, &task("first", child))
        .unwrap();
    bound(&mut parent, "first");
    parent
        .mark_background_coding_task_started("first", 17)
        .unwrap();
    parent
        .record_background_coding_task_terminal(
            "first",
            BackgroundCodingTaskState::Completed,
            "{}",
            Some(23),
        )
        .unwrap();
    parent
        .prepare_background_coding_continuation_task(
            &task("followup", child),
            "first",
            &original.base_commit,
        )
        .unwrap();
    let cancelled = parent
        .record_background_coding_task_terminal(
            "followup",
            BackgroundCodingTaskState::Cancelled,
            "{}",
            None,
        )
        .unwrap();
    assert_eq!(cancelled.start_sequence, None);
    drop(parent);

    let parent = SqliteRuntimeJournal::open(&path, id("parent")).unwrap();
    assert_eq!(
        parent.latest_background_coding_task(child).unwrap(),
        Some(cancelled)
    );

    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE background_coding_tasks SET rowid = 3 WHERE task_id = 'first'",
            [],
        )
        .unwrap();
    assert!(matches!(
        parent.latest_background_coding_task(child),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
}

#[test]
fn latest_background_coding_task_is_scoped_to_parent_and_child() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scoped.db");
    let mut parent = SqliteRuntimeJournal::create(&path, id("parent")).unwrap();
    let mut other = SqliteRuntimeJournal::create_in_database(&path, id("other")).unwrap();
    let child = "coding-aaaaaaaaaaaaaaaaaaaaaaaa";
    let sibling = "coding-bbbbbbbbbbbbbbbbbbbbbbbb";
    let first = parent
        .prepare_background_coding_task(&root(child, "first", dir.path()), &task("first", child))
        .unwrap();
    assert_eq!(other.latest_background_coding_task(child).unwrap(), None);
    let independent = parent
        .prepare_background_coding_task(
            &root(sibling, "independent", dir.path()),
            &task("independent", sibling),
        )
        .unwrap();
    let separate = other
        .prepare_background_coding_task(
            &root(child, "separate", dir.path()),
            &task("separate", child),
        )
        .unwrap();
    assert_eq!(
        parent.latest_background_coding_task(child).unwrap(),
        Some(first)
    );
    assert_eq!(
        parent.latest_background_coding_task(sibling).unwrap(),
        Some(independent)
    );
    assert_eq!(
        other.latest_background_coding_task(child).unwrap(),
        Some(separate)
    );
}

fn admit_three_tasks(path: &Path, child: &str) -> SqliteRuntimeJournal {
    let mut parent = SqliteRuntimeJournal::create(path, id("parent")).unwrap();
    let original = root(child, "z", path.parent().unwrap());
    parent
        .prepare_background_coding_task(&original, &task("z", child))
        .unwrap();
    bound(&mut parent, "z");
    for (previous, next) in [("z", "b"), ("b", "a")] {
        parent
            .record_background_coding_task_terminal(
                previous,
                BackgroundCodingTaskState::Cancelled,
                "{}",
                None,
            )
            .unwrap();
        parent
            .prepare_background_coding_continuation_task(
                &task(next, child),
                "z",
                &original.base_commit,
            )
            .unwrap();
    }
    parent
}

#[test]
fn latest_background_coding_task_survives_clock_changes_vacuum_and_backup() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("order.db");
    let child = "coding-aaaaaaaaaaaaaaaaaaaaaaaa";
    let parent = admit_three_tasks(&path, child);
    let db = Connection::open(&path).unwrap();
    for step in [10, 0] {
        db.execute(
            "UPDATE background_coding_tasks SET admitted_at_milliseconds =
                100 - ?1 * CASE task_id WHEN 'z' THEN 0 WHEN 'b' THEN 1 ELSE 2 END",
            [step],
        )
        .unwrap();
        assert_eq!(
            parent.latest_background_coding_task(child).unwrap(),
            Some(parent.background_coding_task("a").unwrap())
        );
    }
    drop(parent);
    db.execute_batch("VACUUM").unwrap();
    let backup = dir.path().join("backup.db");
    backup_database(&path, &backup).unwrap();
    let reopened = SqliteRuntimeJournal::open(&backup, id("parent")).unwrap();
    assert_eq!(
        reopened
            .latest_background_coding_task(child)
            .unwrap()
            .unwrap()
            .spec
            .task_id,
        "a"
    );
}

#[test]
fn latest_background_coding_task_rejects_reordered_continuations() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("reordered.db");
    let child = "coding-aaaaaaaaaaaaaaaaaaaaaaaa";
    let parent = admit_three_tasks(&path, child);
    let db = Connection::open(&path).unwrap();
    // Supply just the parent dispatch rows used by the lookup. Keep their
    // sequence fixed while changing the physical order of the two continuations.
    db.execute_batch(
        "INSERT INTO runtime_commands
            (session_id, command_id, base_revision, next_revision, event_count, ledger_count)
         VALUES ('parent', 'dispatch', 0, 1, 3, 0);
         INSERT INTO execution_events
            (session_id, sequence, event_id, command_id, ordinal, turn_id,
             timestamp_milliseconds, timestamp_source, payload_json)
         SELECT session_id, rowid, task_id, 'dispatch', rowid - 1, turn_id, 0, 'fixture',
                json_object('kind', 'ToolEffectExecutionStarted', 'payload',
                    json_object('attempt_id', attempt_id, 'tool_call_id', tool_call_id,
                                'effect_id', effect_id, 'intent_digest', intent_digest))
         FROM background_coding_tasks;",
    )
    .unwrap();
    assert_eq!(
        parent.latest_background_coding_task(child).unwrap(),
        Some(parent.background_coding_task("a").unwrap())
    );
    db.execute(
        "UPDATE background_coding_tasks SET rowid = 4 WHERE task_id = 'b'",
        [],
    )
    .unwrap();
    assert!(matches!(
        parent.latest_background_coding_task(child),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
}

#[test]
fn two_task_admission_continuation_and_release_preserve_original_terminal() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("coding.db");
    let mut first_parent = SqliteRuntimeJournal::create(&path, id("parent-a")).unwrap();
    let mut second_parent =
        SqliteRuntimeJournal::create_in_database(&path, id("parent-b")).unwrap();
    let first = task("first", "coding-aaaaaaaaaaaaaaaaaaaaaaaa");
    let first_root = root(&first.child_session_id, &first.task_id, dir.path());
    let admitted = first_parent
        .prepare_background_coding_task(&first_root, &first)
        .unwrap();
    assert_eq!(admitted.state, BackgroundCodingTaskState::Preparing);
    assert_eq!(admitted.start_sequence, None);
    let goals = SessionGoalStore::open(&path).unwrap();
    goals.set(&id("parent-a"), "finish", None).unwrap();
    let turn = TurnId::new("goal-turn").unwrap();
    let context = goals.bind_turn(&id("parent-a"), &turn).unwrap().unwrap();
    assert_eq!(
        goals.background_counts_for(&id("parent-a")).unwrap(),
        (1, 0)
    );
    assert_eq!(
        goals
            .check_automatic_turn(&id("parent-a"), &context)
            .unwrap(),
        None
    );

    bound(&mut first_parent, &first.task_id);
    first_parent
        .mark_background_coding_task_started(&first.task_id, 17)
        .unwrap();
    let active_continuation = task("active-continuation", &first.child_session_id);
    assert!(matches!(
        first_parent.prepare_background_coding_continuation_task(
            &active_continuation,
            &first.task_id,
            &first_root.base_commit,
        ),
        Err(SqliteJournalError::BackgroundCodingTaskConflict { ref task_id, ref detail })
            if task_id == &active_continuation.task_id && detail.contains("unsettled child")
    ));

    let other = task("other", "coding-bbbbbbbbbbbbbbbbbbbbbbbb");
    first_parent
        .prepare_background_coding_task(
            &root(&other.child_session_id, &other.task_id, dir.path()),
            &other,
        )
        .unwrap();
    second_parent
        .prepare_background_coding_task(
            &root(&other.child_session_id, &other.task_id, dir.path()),
            &other,
        )
        .unwrap();
    assert_eq!(MAX_BACKGROUND_CODING_TASKS, 2);
    assert_eq!(
        first_parent.list_background_coding_tasks().unwrap().len(),
        2
    );
    assert_eq!(
        second_parent.list_background_coding_tasks().unwrap().len(),
        1
    );
    assert_eq!(
        first_parent
            .mark_background_coding_task_stop_requested(&other.task_id)
            .unwrap()
            .state,
        BackgroundCodingTaskState::StopRequested
    );
    let third = task("third", "coding-cccccccccccccccccccccccc");
    assert!(matches!(
        first_parent.prepare_background_coding_task(
            &root(&third.child_session_id, &third.task_id, dir.path()),
            &third,
        ),
        Err(SqliteJournalError::BackgroundCodingTaskConflict { ref task_id, .. })
            if task_id == &third.task_id
    ));
    assert!(
        first_parent
            .background_coding_root(&third.child_session_id)
            .is_err()
    );
    let original = first_parent
        .record_background_coding_task_terminal(
            &first.task_id,
            BackgroundCodingTaskState::Completed,
            r#"{"result":"original"}"#,
            Some(23),
        )
        .unwrap();
    assert_eq!(original.start_sequence, Some(17));
    assert_eq!(original.observed_end_sequence, Some(23));

    let mut duplicate = task("duplicate", &first.child_session_id);
    duplicate.attempt_id = first.attempt_id.clone();
    duplicate.effect_id = first.effect_id.clone();
    assert!(
        first_parent
            .prepare_background_coding_continuation_task(
                &duplicate,
                &first.task_id,
                &first_root.base_commit,
            )
            .is_err()
    );
    let followup = task("followup", &first.child_session_id);
    assert!(
        first_parent
            .prepare_background_coding_continuation_task(
                &followup,
                "different-owner",
                &first_root.base_commit,
            )
            .is_err()
    );
    assert!(first_parent.prepare_background_coding_continuation_task(
        &followup, &first.task_id, &"b".repeat(40),
    ).is_err());
    first_parent
        .prepare_background_coding_continuation_task(
            &followup,
            &first.task_id,
            &first_root.base_commit,
        )
        .unwrap();
    assert_eq!(
        first_parent.background_coding_task(&first.task_id).unwrap(),
        original
    );
    assert_eq!(
        first_parent
            .background_coding_root(&first.child_session_id)
            .unwrap()
            .spec,
        first_root
    );
    first_parent
        .mark_background_coding_task_started(&followup.task_id, 31)
        .unwrap();
    first_parent
        .record_background_coding_task_terminal(
            &followup.task_id,
            BackgroundCodingTaskState::Failed,
            r#"{"reason":"provider failed"}"#,
            Some(35),
        )
        .unwrap();
    first_parent
        .record_background_coding_task_terminal(
            &other.task_id,
            BackgroundCodingTaskState::Cancelled,
            r#"{"reason":"stopped"}"#,
            None,
        )
        .unwrap();
    assert_eq!(
        first_parent.background_coding_dispatch_barrier().unwrap(),
        None
    );
    assert_eq!(
        first_parent
            .background_coding_root(&first.child_session_id)
            .unwrap()
            .lifetime,
        BackgroundCodingRootLifetime::Retained
    );
    assert_eq!(
        first_parent.background_coding_task(&first.task_id).unwrap(),
        original
    );

    first_parent
        .mark_background_coding_root_release_pending(&first.child_session_id)
        .unwrap();
    assert!(matches!(
        first_parent.background_coding_dispatch_barrier().unwrap(),
        Some(BackgroundCodingDispatchBarrier::RootPending { .. })
    ));
    assert_eq!(
        goals.background_counts_for(&id("parent-a")).unwrap(),
        (0, 0)
    );
    assert_eq!(
        goals
            .check_automatic_turn(&id("parent-a"), &context)
            .unwrap(),
        Some(GoalDispatchDenial::BackgroundCodingUnresolved)
    );
    assert_eq!(
        goals
            .report(
                &id("parent-a"),
                &context,
                &turn,
                GoalStatus::Complete,
                "done"
            )
            .unwrap(),
        GoalReportResult::RefusedBackgroundCodingRoot {
            child_session_id: first.child_session_id.clone(),
            lifetime: BackgroundCodingRootLifetime::ReleasePending,
        }
    );
    assert_eq!(
        goals
            .get(&id("parent-a"))
            .unwrap()
            .unwrap()
            .unknown_requests,
        0
    );
    assert!(
        first_parent
            .prepare_background_coding_task(
                &root(&third.child_session_id, &third.task_id, dir.path()),
                &third,
            )
            .is_err()
    );
    first_parent
        .mark_background_coding_root_released(&first.child_session_id)
        .unwrap();
    assert_eq!(
        first_parent.background_coding_task(&first.task_id).unwrap(),
        original
    );
    assert!(
        first_parent
            .prepare_background_coding_continuation_task(
                &task("after-release", &first.child_session_id),
                &first.task_id,
                &first_root.base_commit,
            )
            .is_err()
    );
    first_parent
        .prepare_background_coding_task(
            &root(&third.child_session_id, &third.task_id, dir.path()),
            &third,
        )
        .unwrap();
}

#[test]
fn reopen_marks_both_tasks_and_roots_unknown_and_blocks_automatic_turns() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("reopen.db");
    let parent_id = id("reopen-parent");
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    let spec = task("live", "coding-dddddddddddddddddddddddd");
    parent
        .prepare_background_coding_task(
            &root(&spec.child_session_id, &spec.task_id, dir.path()),
            &spec,
        )
        .unwrap();
    let goals = SessionGoalStore::open(&path).unwrap();
    let goal = goals.set(&parent_id, "finish", None).unwrap();
    let context = GoalRequestContext {
        generation: goal.generation,
        accepted_turn_id: None,
    };
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (1, 0));
    assert_eq!(
        goals.check_automatic_turn(&parent_id, &context).unwrap(),
        None
    );
    let sibling = task("sibling", "coding-eeeeeeeeeeeeeeeeeeeeeeee");
    parent
        .prepare_background_coding_task(
            &root(&sibling.child_session_id, &sibling.task_id, dir.path()),
            &sibling,
        )
        .unwrap();
    bound(&mut parent, &sibling.task_id);
    parent
        .mark_background_coding_task_started(&sibling.task_id, 3)
        .unwrap();
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (2, 0));
    drop(parent);

    let readonly = SqliteRuntimeJournal::open_read_only(&path, parent_id.clone()).unwrap();
    assert_eq!(
        readonly
            .background_coding_task(&spec.task_id)
            .unwrap()
            .state,
        BackgroundCodingTaskState::Preparing
    );
    assert_eq!(
        readonly
            .background_coding_task(&sibling.task_id)
            .unwrap()
            .state,
        BackgroundCodingTaskState::Running
    );
    drop(readonly);
    let mut reopened = SqliteRuntimeJournal::open(&path, parent_id.clone()).unwrap();
    reopened
        .mark_nonterminal_background_coding_tasks_unknown("supervisor lost")
        .unwrap();
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (0, 2));
    for task in [&spec, &sibling] {
        assert_eq!(
            reopened
                .background_coding_task(&task.task_id)
                .unwrap()
                .state,
            BackgroundCodingTaskState::OutcomeUnknown
        );
        assert_eq!(
            reopened
                .background_coding_root(&task.child_session_id)
                .unwrap()
                .lifetime,
            BackgroundCodingRootLifetime::OutcomeUnknown
        );
    }
    assert_eq!(
        goals.check_automatic_turn(&parent_id, &context).unwrap(),
        Some(GoalDispatchDenial::BackgroundCodingUnresolved)
    );
    assert_eq!(
        goals
            .begin_request(
                &parent_id,
                &context,
                &ModelAttemptId::new("request").unwrap(),
                GoalRequestScope::ParentModel
            )
            .unwrap(),
        GoalDispatchStart::Denied(GoalDispatchDenial::BackgroundCodingUnresolved)
    );

    goals.set_budget(&parent_id, Some(2)).unwrap();
    let GoalDispatchStart::Allowed(ticket) = goals
        .begin_request(
            &parent_id,
            &context,
            &ModelAttemptId::new("budgeted-child").unwrap(),
            GoalRequestScope::CodingChild,
        )
        .unwrap()
    else {
        panic!("the coding child request should be admitted");
    };
    assert!(goals.settle(&parent_id, &ticket, Some(1)).unwrap());
    let db = Connection::open(&path).unwrap();
    db.execute_batch("ALTER TABLE background_coding_tasks RENAME TO unavailable_coding_tasks")
        .unwrap();
    drop(db);
    assert!(
        goals
            .check_successor_request(&parent_id, &context, GoalRequestScope::ParentModel)
            .is_err()
    );
    goals.set_budget(&parent_id, Some(1)).unwrap();
    let error = goals
        .check_request(&parent_id, &context, GoalRequestScope::ParentModel)
        .unwrap_err();
    assert!(error.to_string().contains("token budget reached"));
    assert_eq!(
        goals
            .check_successor_request(&parent_id, &context, GoalRequestScope::ParentModel)
            .unwrap(),
        Some(GoalDispatchDenial::Budget)
    );
    let goal = goals.get(&parent_id).unwrap().unwrap();
    assert_eq!(goal.status, GoalStatus::BudgetLimited);
    assert_eq!(goal.unknown_requests, 0);
}

#[test]
fn unknown_sibling_blocks_admission_and_dispatch_while_another_task_runs() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("unknown-sibling.db");
    let parent_id = id("unknown-sibling-parent");
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    let running = task("running", "coding-000000000000000000000000");
    let unknown = task("unknown", "coding-111111111111111111111111");
    for spec in [&running, &unknown] {
        parent
            .prepare_background_coding_task(
                &root(&spec.child_session_id, &spec.task_id, dir.path()),
                spec,
            )
            .unwrap();
        bound(&mut parent, &spec.task_id);
        parent
            .mark_background_coding_task_started(&spec.task_id, 1)
            .unwrap();
    }
    assert_eq!(parent.background_coding_dispatch_barrier().unwrap(), None);
    parent
        .record_background_coding_task_terminal(
            &unknown.task_id,
            BackgroundCodingTaskState::OutcomeUnknown,
            r#"{"reason":"lost"}"#,
            None,
        )
        .unwrap();
    assert_eq!(
        parent.background_coding_dispatch_barrier().unwrap(),
        Some(BackgroundCodingDispatchBarrier::TaskOutcomeUnknown {
            task_id: unknown.task_id.clone(),
        })
    );
    let goals = SessionGoalStore::open(&path).unwrap();
    let goal = goals.set(&parent_id, "finish", None).unwrap();
    let context = GoalRequestContext {
        generation: goal.generation,
        accepted_turn_id: None,
    };
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (1, 1));
    assert_eq!(
        goals.check_automatic_turn(&parent_id, &context).unwrap(),
        Some(GoalDispatchDenial::BackgroundCodingUnresolved)
    );
    let next = task("next", "coding-222222222222222222222222");
    let next_root = root(&next.child_session_id, &next.task_id, dir.path());
    let assert_blocked = |parent: &mut SqliteRuntimeJournal| {
        assert!(matches!(
            parent.prepare_background_coding_task(&next_root, &next),
            Err(SqliteJournalError::BackgroundCodingTaskConflict { ref task_id, ref detail })
                if task_id == &unknown.task_id && detail.contains("outcome-unknown")
        ));
    };
    assert_blocked(&mut parent);
    parent
        .record_background_coding_task_terminal(
            &running.task_id,
            BackgroundCodingTaskState::Failed,
            r#"{"reason":"finished"}"#,
            None,
        )
        .unwrap();
    assert_blocked(&mut parent);
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (0, 1));
    assert!(
        parent
            .background_coding_root(&next.child_session_id)
            .is_err()
    );
}

#[test]
fn admission_insert_failure_rolls_back_new_root() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("admission-rollback.db");
    let mut parent = SqliteRuntimeJournal::create(&path, id("rollback-parent")).unwrap();
    let first = task("first", "coding-333333333333333333333333");
    let first_root = root(&first.child_session_id, &first.task_id, dir.path());
    let saved = parent
        .prepare_background_coding_task(&first_root, &first)
        .unwrap();
    let mut duplicate = task("duplicate", "coding-444444444444444444444444");
    duplicate.attempt_id = first.attempt_id.clone();
    duplicate.effect_id = first.effect_id.clone();
    assert!(matches!(
        parent.prepare_background_coding_task(
            &root(&duplicate.child_session_id, &duplicate.task_id, dir.path()),
            &duplicate,
        ),
        Err(SqliteJournalError::BackgroundCodingTaskConflict { ref task_id, .. })
            if task_id == &duplicate.task_id
    ));
    assert!(matches!(
        parent.background_coding_root(&duplicate.child_session_id),
        Err(SqliteJournalError::BackgroundCodingTaskNotFound { .. })
    ));
    assert_eq!(
        parent.background_coding_task(&first.task_id).unwrap(),
        saved
    );
    assert_eq!(
        parent
            .background_coding_root(&first.child_session_id)
            .unwrap()
            .spec,
        first_root
    );
    assert_eq!(parent.list_background_coding_tasks().unwrap().len(), 1);
}

#[test]
fn admission_lost_ack_keeps_typed_commit_outcome_unknown() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("admission-lost-ack.db");
    let mut parent = SqliteRuntimeJournal::create(&path, id("lost-ack-parent")).unwrap();
    let first = task("first", "coding-555555555555555555555555");
    let saved = parent
        .prepare_background_coding_task(
            &root(&first.child_session_id, &first.task_id, dir.path()),
            &first,
        )
        .unwrap();
    let next = task("next", "coding-666666666666666666666666");
    let fault_path = path.clone();
    parent.set_commit_observer(move |stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            Connection::open(&fault_path)
                .unwrap()
                .execute_batch(
                    "ALTER TABLE background_coding_tasks RENAME TO coding_ack_unavailable",
                )
                .unwrap();
        }
    });
    assert!(matches!(
        parent.prepare_background_coding_task(
            &root(&next.child_session_id, &next.task_id, dir.path()),
            &next,
        ),
        Err(SqliteJournalError::BackgroundCodingTaskCommitOutcomeUnknown { ref task_id, .. })
            if task_id == &next.task_id
    ));
    let db = Connection::open(&path).unwrap();
    let committed: i64 = db.query_row(
        "SELECT count(*) FROM coding_ack_unavailable WHERE task_id = ?1 AND state = 'preparing'",
        [&next.task_id],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(committed, 1);
    db.execute_batch("ALTER TABLE coding_ack_unavailable RENAME TO background_coding_tasks")
        .unwrap();
    parent.set_commit_observer(|_| {});
    assert_eq!(
        parent.background_coding_task(&first.task_id).unwrap(),
        saved
    );
    assert_eq!(
        parent.background_coding_task(&next.task_id).unwrap().spec,
        next
    );
    assert_eq!(
        parent
            .background_coding_root(&next.child_session_id)
            .unwrap()
            .spec
            .root_owner_task_id,
        next.task_id
    );
}

#[test]
fn known_preparation_failure_retains_allocated_root_and_rejects_guessed_end() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("failed-prepare.db");
    let mut parent = SqliteRuntimeJournal::create(&path, id("failed-prepare-parent")).unwrap();
    let first = task("failed-prepare", "coding-111111111111111111111111");
    parent
        .prepare_background_coding_task(
            &root(&first.child_session_id, &first.task_id, dir.path()),
            &first,
        )
        .unwrap();
    assert!(
        parent
            .record_background_coding_task_terminal(
                &first.task_id,
                BackgroundCodingTaskState::Completed,
                r#"{"result":"unstarted"}"#,
                None,
            )
            .is_err()
    );
    assert!(
        parent
            .record_background_coding_task_terminal(
                &first.task_id,
                BackgroundCodingTaskState::Failed,
                r#"{"reason":"preparation failed"}"#,
                Some(1),
            )
            .is_err()
    );
    let failed = parent
        .record_background_coding_task_terminal(
            &first.task_id,
            BackgroundCodingTaskState::Failed,
            r#"{"reason":"preparation failed"}"#,
            None,
        )
        .unwrap();
    assert_eq!(failed.state, BackgroundCodingTaskState::Failed);
    assert_eq!(failed.start_sequence, None);
    assert_eq!(failed.observed_end_sequence, None);
    let saved = parent
        .background_coding_root(&first.child_session_id)
        .unwrap();
    assert_eq!(saved.setup_phase, BackgroundCodingSetupPhase::Allocated);
    assert_eq!(saved.lifetime, BackgroundCodingRootLifetime::Retained);
    assert_eq!(parent.background_coding_dispatch_barrier().unwrap(), None);
    assert!(
        parent
            .prepare_background_coding_continuation_task(
                &task("not-bound", &first.child_session_id),
                &first.task_id,
                &saved.spec.base_commit,
            )
            .is_err()
    );
    let second = task("after-failure", "coding-222222222222222222222222");
    parent
        .prepare_background_coding_task(
            &root(&second.child_session_id, &second.task_id, dir.path()),
            &second,
        )
        .unwrap();
    assert_eq!(
        parent.background_coding_task(&first.task_id).unwrap(),
        failed
    );
}

#[test]
fn parent_scoped_queries_use_partial_indexes_and_deferred_root_fk() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("indexes.db");
    let parent_id = id("index-parent");
    drop(SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap());
    let mut db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    for (query, index) in [
        (
            "EXPLAIN QUERY PLAN SELECT count(*) FROM background_coding_tasks INDEXED BY background_coding_tasks_one_unsettled_child WHERE session_id = ?1 AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')",
            "background_coding_tasks_one_unsettled_child",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT task_id FROM background_coding_tasks INDEXED BY background_coding_tasks_one_unsettled_child WHERE session_id = ?1 AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown') AND state = 'outcome_unknown' LIMIT 1",
            "background_coding_tasks_one_unsettled_child",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT child_session_id, lifetime FROM background_coding_roots WHERE session_id = ?1 AND lifetime IN ('release_pending', 'outcome_unknown') LIMIT 1",
            "background_coding_roots_pending",
        ),
    ] {
        let mut stmt = db.prepare(query).unwrap();
        let detail = stmt
            .query_map([parent_id.as_str()], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(detail.contains(index), "{detail}");
        assert!(detail.contains("session_id=?"), "{detail}");
    }
    let mut stmt = db.prepare(
        "EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM background_coding_tasks WHERE session_id = ?1 AND child_session_id = ?2 AND state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown'))",
    ).unwrap();
    let detail = stmt
        .query_map(params![parent_id.as_str(), "child"], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(" ");
    assert!(
        detail.contains("background_coding_tasks_child")
            || detail.contains("background_coding_tasks_one_unsettled_child"),
        "{detail}"
    );
    assert!(
        detail.contains("session_id=? AND child_session_id=?"),
        "{detail}"
    );
    drop(stmt);
    let mut stmt = db
        .prepare(
            "EXPLAIN QUERY PLAN SELECT task_id FROM background_coding_tasks
        WHERE session_id = ?1 AND attempt_id = ?2 AND effect_id = ?3",
        )
        .unwrap();
    let detail = stmt
        .query_map(params![parent_id.as_str(), "attempt", "effect"], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(" ");
    assert!(
        detail.contains("sqlite_autoindex_background_coding_tasks"),
        "{detail}"
    );
    drop(stmt);
    let spec = root("coding-eeeeeeeeeeeeeeeeeeeeeeee", "orphan", dir.path());
    let tx = db.transaction().unwrap();
    tx.execute(
        "INSERT INTO background_coding_roots VALUES (?1, ?2, ?3, ?4, 'sha1', ?5, ?6, ?7, ?8, ?9, 'allocated', 'preparing', 1, 1)",
        params![parent_id.as_str(), spec.child_session_id, spec.root_owner_task_id, spec.base_commit,
            serde_json::to_string(&spec.materialization_policy).unwrap(), spec.owner_container_path,
            serde_json::to_string(&spec.owner_container_identity).unwrap(), spec.workspace_id,
            serde_json::to_string(&spec.root_identity).unwrap()],
    ).unwrap();
    assert!(tx.commit().is_err());
    let count: i64 = db
        .query_row("SELECT count(*) FROM background_coding_roots", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn readonly_attempt_effect_lookup_is_parent_scoped_and_keeps_confirmed_bounds() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("lookup.db");
    let cas = dir.path().join("cas");
    let mut first_parent = SqliteRuntimeJournal::create(&path, id("lookup-a")).unwrap();
    first_parent.bind_cas_root(&cas).unwrap();
    let mut second_parent =
        SqliteRuntimeJournal::create_in_database(&path, id("lookup-b")).unwrap();
    let first = task("lookup-first", "coding-333333333333333333333333");
    let mut second = task("lookup-second", "coding-444444444444444444444444");
    second.attempt_id = first.attempt_id.clone();
    second.effect_id = first.effect_id.clone();
    first_parent
        .prepare_background_coding_task(
            &root(&first.child_session_id, &first.task_id, dir.path()),
            &first,
        )
        .unwrap();
    second_parent
        .prepare_background_coding_task(
            &root(&second.child_session_id, &second.task_id, dir.path()),
            &second,
        )
        .unwrap();
    bound(&mut first_parent, &first.task_id);
    first_parent
        .mark_background_coding_task_started(&first.task_id, 8)
        .unwrap();
    first_parent
        .record_background_coding_task_terminal(
            &first.task_id,
            BackgroundCodingTaskState::Completed,
            r#"{"result":"first"}"#,
            Some(12),
        )
        .unwrap();
    let first_store = first_parent.tool_output_store(&cas).unwrap();
    let second_store = second_parent.tool_output_store(&cas).unwrap();
    let (preview_task, preview_root, preview_database) = first_store
        .read_background_coding_workspace(&first.task_id)
        .unwrap();
    assert_eq!(preview_task.spec, first);
    assert_eq!(preview_database, path);
    assert_eq!(preview_root.spec.child_session_id, first.child_session_id);
    assert!(
        second_store
            .read_background_coding_workspace(&first.task_id)
            .is_err()
    );
    assert_eq!(
        first_store
            .read_background_coding_root(&first.child_session_id)
            .unwrap(),
        first_parent
            .background_coding_root(&first.child_session_id)
            .unwrap()
    );
    assert!(
        second_store
            .read_background_coding_root(&first.child_session_id)
            .is_err()
    );
    let attempt = ModelAttemptId::new(first.attempt_id.as_str()).unwrap();
    let effect = EffectId::new(first.effect_id.as_str()).unwrap();
    let saved = first_store
        .read_background_coding_task(&attempt, &effect)
        .unwrap()
        .unwrap();
    assert_eq!(saved.spec.task_id, first.task_id);
    assert_eq!(
        (saved.start_sequence, saved.observed_end_sequence),
        (Some(8), Some(12))
    );
    assert_eq!(
        second_store
            .read_background_coding_task(&attempt, &effect)
            .unwrap()
            .unwrap()
            .spec
            .task_id,
        second.task_id
    );
    assert_eq!(
        first_store
            .read_background_coding_task(&attempt, &EffectId::new("other-effect").unwrap())
            .unwrap(),
        None
    );
}

#[test]
fn exact_schema_rejects_tampered_coding_table_and_indexes_on_open_and_backup() {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("source.db");
    let parent = id("tamper-parent");
    drop(SqliteRuntimeJournal::create(&source, parent.clone()).unwrap());
    let backup = dir.path().join("canonical-backup.db");
    backup_database(&source, &backup).unwrap();
    validate_database_backup(&backup, &dir.path().join("cas")).unwrap();
    drop(SqliteRuntimeJournal::open(&source, parent.clone()).unwrap());
    drop(SqliteRuntimeJournal::open_read_only(&backup, parent.clone()).unwrap());
    for path in [&source, &backup] {
        let db = Connection::open(path).unwrap();
        let sql: String = db.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = 'background_coding_tasks_one_unsettled_child'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(
            sql,
            "CREATE UNIQUE INDEX background_coding_tasks_one_unsettled_child ON background_coding_tasks(session_id, child_session_id) WHERE state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')"
        );
        let old_index: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'background_coding_tasks_one_unsettled_parent'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(old_index, 0);
    }
    for (name, sql) in [
        (
            "table",
            "ALTER TABLE background_coding_tasks ADD COLUMN extra TEXT",
        ),
        (
            "root-table",
            "ALTER TABLE background_coding_roots ADD COLUMN extra TEXT",
        ),
        (
            "pending-delete-table",
            "ALTER TABLE pending_session_delete ADD COLUMN extra TEXT",
        ),
        (
            "unsettled",
            "DROP INDEX background_coding_tasks_one_unsettled_child; CREATE INDEX background_coding_tasks_one_unsettled_child ON background_coding_tasks(session_id, child_session_id)",
        ),
        (
            "child",
            "DROP INDEX background_coding_tasks_child; CREATE INDEX background_coding_tasks_child ON background_coding_tasks(child_session_id)",
        ),
        (
            "pending",
            "DROP INDEX background_coding_roots_pending; CREATE INDEX background_coding_roots_pending ON background_coding_roots(session_id)",
        ),
    ] {
        let damaged = dir.path().join(format!("{name}.db"));
        backup_database(&source, &damaged).unwrap();
        let db = Connection::open(&damaged).unwrap();
        db.execute_batch(sql).unwrap();
        drop(db);
        assert!(matches!(
            SqliteRuntimeJournal::open_read_only(&damaged, parent.clone()),
            Err(SqliteJournalError::CorruptDatabase { .. })
        ));
        assert!(matches!(
            validate_database_backup(&damaged, &dir.path().join("cas")),
            Err(SqliteJournalError::CorruptDatabase { .. })
        ));
    }
}

#[test]
fn schema_30_gate_preserves_database_and_live_wal_bytes() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("old30.db");
    let parent = id("old30-parent");
    drop(SqliteRuntimeJournal::create(&path, parent.clone()).unwrap());
    let old = Connection::open(&path).unwrap();
    old.execute_batch(
        "DROP INDEX background_coding_tasks_one_unsettled_child;
         CREATE UNIQUE INDEX background_coding_tasks_one_unsettled_parent ON background_coding_tasks(session_id) WHERE state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown');
         PRAGMA user_version = 30;",
    ).unwrap();
    let sql: String = old.query_row(
        "SELECT sql FROM sqlite_schema WHERE name = 'background_coding_tasks_one_unsettled_parent'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(
        sql,
        "CREATE UNIQUE INDEX background_coding_tasks_one_unsettled_parent ON background_coding_tasks(session_id) WHERE state IN ('preparing', 'running', 'stop_requested', 'outcome_unknown')"
    );
    let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
    let database_bytes = std::fs::read(&path).unwrap();
    let wal_bytes = std::fs::read(&wal).unwrap();
    for result in [
        SqliteRuntimeJournal::open(&path, parent.clone()),
        SqliteRuntimeJournal::open_read_only(&path, parent.clone()),
        SqliteRuntimeJournal::create_in_database(&path, id("old30-new-session")),
    ] {
        assert!(matches!(
            result,
            Err(SqliteJournalError::UnsupportedDatabaseSchema {
                observed: 30,
                supported: DATABASE_SCHEMA_VERSION
            })
        ));
    }
    assert!(SessionGoalStore::open(&path).is_err());
    assert!(matches!(
        validate_database_backup(&path, &dir.path().join("cas")),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed: 30, .. })
    ));
    let destination = dir.path().join("backup.db");
    assert!(matches!(
        backup_database(&path, &destination),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed: 30, .. })
    ));
    assert!(!destination.exists());
    assert_eq!(std::fs::read(&path).unwrap(), database_bytes);
    assert_eq!(std::fs::read(&wal).unwrap(), wal_bytes);
    drop(old);
}

#[test]
fn schema_29_gate_preserves_database_and_live_wal_bytes() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("old29.db");
    let parent = id("old29-parent");
    drop(SqliteRuntimeJournal::create(&path, parent.clone()).unwrap());
    let old = Connection::open(&path).unwrap();
    old.execute_batch(
        "PRAGMA foreign_keys = OFF;
         DROP TABLE background_coding_tasks;
         DROP TABLE background_coding_roots;
         DROP TABLE pending_session_delete;
         CREATE TABLE pending_session_delete (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            operation_id TEXT NOT NULL UNIQUE CHECK(length(operation_id) > 0),
            database_id TEXT NOT NULL CHECK(length(database_id) = 64 AND database_id = lower(database_id)),
            deleted_sessions_json TEXT NOT NULL,
            child_candidates_json TEXT NOT NULL,
            cas_candidates_json TEXT NOT NULL
         ) STRICT;
         PRAGMA user_version = 29;"
    ).unwrap();
    let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
    let database_bytes = std::fs::read(&path).unwrap();
    let wal_bytes = std::fs::read(&wal).unwrap();
    for result in [
        SqliteRuntimeJournal::open(&path, parent.clone()),
        SqliteRuntimeJournal::open_read_only(&path, parent.clone()),
        SqliteRuntimeJournal::create_in_database(&path, id("old29-new-session")),
    ] {
        assert!(matches!(
            result,
            Err(SqliteJournalError::UnsupportedDatabaseSchema {
                observed: 29,
                supported: DATABASE_SCHEMA_VERSION
            })
        ));
    }
    assert!(SessionGoalStore::open(&path).is_err());
    let destination = dir.path().join("backup.db");
    assert!(matches!(
        backup_database(&path, &destination),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed: 29, .. })
    ));
    assert!(!destination.exists());
    assert_eq!(std::fs::read(&path).unwrap(), database_bytes);
    assert_eq!(std::fs::read(&wal).unwrap(), wal_bytes);
    drop(old);
}

#[test]
fn delete_keeps_coding_root_candidate_and_deletes_both_fk_tables_atomically() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("delete.db");
    let parent_id = id("delete-parent");
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    let spec = task("pending-delete", "coding-ffffffffffffffffffffffff");
    let original_root = root(&spec.child_session_id, &spec.task_id, dir.path());
    parent
        .prepare_background_coding_task(&original_root, &spec)
        .unwrap();
    let scope = SqliteRuntimeJournal::delete_scope(&path, &parent_id).unwrap();
    assert_eq!(scope.coding_roots.len(), 1);
    assert!(scope.coding_roots[0].has_unsettled_task);
    assert!(
        scope
            .unresolved
            .iter()
            .any(|item| item.kind == DeleteUnresolvedKind::BackgroundCoding)
    );
    assert_eq!(scope.record_counts["background_coding_tasks"], 1);
    assert_eq!(scope.record_counts["background_coding_roots"], 1);
    let children = vec![DeleteChildRef {
        parent_session_id: parent_id.clone(),
        kind: DeleteChildKind::Coding,
        id: id(&spec.child_session_id),
        expected_scope: "absent-v1".into(),
        unresolved: vec![],
        database_id: None,
        cas_store_id: None,
        cas_candidates: vec![],
    }];
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &children).unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::apply_session_delete(
            &path,
            &parent_id,
            &children,
            &preview.scope_token,
            false
        ),
        Err(SqliteJournalError::SessionDeleteHasUnresolvedWork { .. })
    ));
    parent
        .mark_background_coding_task_stop_requested(&spec.task_id)
        .unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::apply_session_delete(
            &path,
            &parent_id,
            &children,
            &preview.scope_token,
            true
        ),
        Err(SqliteJournalError::SessionDeleteScopeStale)
    ));
    drop(parent);
    let scope = SqliteRuntimeJournal::delete_scope(&path, &parent_id).unwrap();
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &children).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &path,
        &parent_id,
        &children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    assert_eq!(pending.coding_roots[0].root.spec, original_root);
    assert!(pending.coding_roots[0].has_unsettled_task);
    let pending = SqliteRuntimeJournal::retain_pending_coding_root(
        &path,
        &pending.operation_id,
        &parent_id,
        &spec.child_session_id,
        "worker stop not established",
    )
    .unwrap();
    assert_eq!(
        pending.coding_roots[0].retained_reason.as_deref(),
        Some("worker stop not established")
    );
    assert!(matches!(
        SqliteRuntimeJournal::finish_pending_session_delete(&path, &pending.operation_id),
        Err(SqliteJournalError::SessionDeletePending)
    ));
    let db = Connection::open(&path).unwrap();
    let count: i64 = db.query_row(
        "SELECT (SELECT count(*) FROM background_coding_tasks) + (SELECT count(*) FROM background_coding_roots)",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(count, 0);
    let violations: i64 = db
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    let reread = SqliteRuntimeJournal::pending_session_delete(&path)
        .unwrap()
        .unwrap();
    assert_eq!(reread.coding_roots, pending.coding_roots);
}

#[test]
fn fork_does_not_inherit_background_coding_execution_ownership() {
    use codepursuit_core::{
        AccountProfileIdentity, PlatformFileIdentityV1, ProviderApiSurfaceV1, ProviderEndpointV1,
        ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
        WorkspaceRootBindingV1,
    };
    use codepursuit_protocol::WorkspaceId;
    use codepursuit_storage::SessionDescriptor;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("fork.db");
    let mut parent = SqliteRuntimeJournal::create(&path, id("fork-parent")).unwrap();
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
    parent.bind_session_descriptor(&descriptor).unwrap();
    parent
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            WorkspaceId::new("fork-workspace").unwrap(),
            PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
        ))
        .unwrap();
    let spec = task("forked-work", "coding-0123456789abcdef01234567");
    parent
        .prepare_background_coding_task(
            &root(&spec.child_session_id, &spec.task_id, dir.path()),
            &spec,
        )
        .unwrap();
    let fork_id = id("fork-child");
    parent.fork_current(fork_id.clone(), Revision(0)).unwrap();
    let fork = SqliteRuntimeJournal::open(&path, fork_id).unwrap();
    assert!(fork.list_background_coding_tasks().unwrap().is_empty());
    assert!(fork.background_coding_root(&spec.child_session_id).is_err());
    assert_eq!(
        parent.background_coding_task(&spec.task_id).unwrap().state,
        BackgroundCodingTaskState::Preparing
    );
}

#[test]
fn acknowledging_one_interrupted_task_only_unblocks_its_parent_dispatch() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("interrupted.db");
    let session = id("parent");
    let mut journal = SqliteRuntimeJournal::create(&path, session.clone()).unwrap();
    let first = task("first", "coding-111111111111111111111111");
    let second = task("second", "coding-222222222222222222222222");
    for spec in [&first, &second] {
        journal
            .prepare_background_coding_task(
                &root(&spec.child_session_id, &spec.task_id, dir.path()),
                spec,
            )
            .unwrap();
        assert!(matches!(
            journal.acknowledge_background_coding_task(&spec.task_id),
            Err(SqliteJournalError::BackgroundCodingTaskConflict { .. })
        ));
    }
    journal
        .mark_nonterminal_background_coding_tasks_unknown("owner lost")
        .unwrap();
    let acknowledged = journal.acknowledge_background_coding_task("first").unwrap();
    assert!(acknowledged.parent_acknowledged_at_milliseconds.is_some());
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session).unwrap();
    assert_eq!(
        journal.acknowledge_background_coding_task("first").unwrap(),
        acknowledged
    );
    assert_eq!(
        journal.background_coding_dispatch_barrier().unwrap(),
        Some(BackgroundCodingDispatchBarrier::TaskOutcomeUnknown {
            task_id: second.task_id
        }),
    );
    journal
        .acknowledge_background_coding_task("second")
        .unwrap();
    assert_eq!(journal.background_coding_dispatch_barrier().unwrap(), None);
    assert!(
        journal
            .mark_background_coding_root_release_pending(&first.child_session_id)
            .is_err()
    );
    let third = task("third", "coding-333333333333333333333333");
    journal
        .prepare_background_coding_task(
            &root(&third.child_session_id, &third.task_id, dir.path()),
            &third,
        )
        .unwrap();
    journal
        .record_background_coding_task_terminal(
            &third.task_id,
            BackgroundCodingTaskState::Failed,
            "{}",
            None,
        )
        .unwrap();
    journal
        .mark_background_coding_root_release_pending(&third.child_session_id)
        .unwrap();
    assert_eq!(
        journal.background_coding_dispatch_barrier().unwrap(),
        Some(BackgroundCodingDispatchBarrier::RootPending {
            child_session_id: third.child_session_id,
            lifetime: BackgroundCodingRootLifetime::ReleasePending,
        })
    );
}
