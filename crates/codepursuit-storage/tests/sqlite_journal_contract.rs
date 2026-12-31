use codepursuit_core::{
    AccountProfileIdentity, AssistantContinuation, AuthorizationDecision, CasSensitivity,
    CommittedAssistantItem, ContextLimitSource, ContextSummary, EffectExecutor, EffectRecovery,
    ExpectedWorkspaceBaseV1, FinalizedToolCall, InputAttachment, InputAttachmentLineRange,
    InputAttachmentPath, InputAttachmentSelection, InputConsumption, InputImageCropV1,
    InputImageFitV1, InputImageOrigin, InputImageTransformV1, JournalCommit,
    MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationOperation, ModelAttemptState,
    ModelContextLimits, PlannedEffect, PlatformFileIdentityV1, ProviderApiSurfaceV1,
    ProviderEndpointV1, ProviderKind, ProviderModelIdentity, ProviderServiceTier, ProviderSpeed,
    ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint, ProviderUsage,
    ReducerAction, ReducerCommand, ReducerEvent, RuntimeDriver, RuntimeJournal, RuntimePortError,
    RuntimePortErrorKind, RuntimeProgress, RuntimeStep, SemanticLedgerEntry, SessionState,
    Sha256Digest, ToolEffectPhase, ToolIntent, ToolIntentBindingV1, ToolPlanner, ToolPrincipal,
    ToolPrincipalKind, ToolProposal, TurnTerminalState, UsageFinality, UsageSource,
    WorkspaceRelativePathV1, WorkspaceRootBindingV1, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CANONICAL_DIGEST_INPUT_VERSION_V1,
    CanonicalToolOutcome, CheckpointId, CommandId, ContextEpoch, DURABLE_EVENT_SCHEMA_VERSION,
    EffectId, EffectOutcome, EventSequence, LocalShellOutcomeCommittedPayload, LocalShellScope,
    LocalShellStartedPayload, ModelAttemptId, ReviewOutcomeCommittedPayload, ReviewStartedPayload,
    Revision, SessionId, ToolCallId, ToolOutputReference, ToolOutputStream, TurnId, WorkspaceId,
    WorkspaceMutationId,
};
use codepursuit_storage::{
    AnthropicThinkingSelection, BackgroundProcessTaskSpec, BackgroundProcessTaskState,
    BackgroundResearchTaskSpec, BackgroundResearchTaskState, DATABASE_SCHEMA_VERSION,
    DatabaseBackupSummary, FollowUpQueueKind, GeminiThinkingSelection, InputAttempt,
    InputSubmission, MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS, MAX_BACKGROUND_RESEARCH_TASKS,
    MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES, MAX_INPUT_MATERIAL_BYTES, MAX_RECOVERED_INPUTS,
    MutationBlobInput, PrepareMutationRequest, RecoveredInput, RecoveredInputState,
    RecoveryEditSnapshot, SQLITE_BUSY_TIMEOUT_MS, SessionCatalogCursor, SessionCatalogDirection,
    SessionCatalogEntry, SessionCatalogReader, SessionCollaborationMode, SessionDescriptor,
    SessionFirstRequestPreview, SessionGoalStore, SessionInputDraft, SqliteJournalError,
    SqliteRuntimeJournal, backup_database, validate_database_backup,
};
use codepursuit_testkit::{
    DeterministicIds, FakeEffectExecutor, FakeEffectStep, FakeToolPlanner, FixtureProvider,
    FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest, RecordingAuthorizer,
    ScriptedApproval,
};
use rusqlite::{Connection, params};
use std::panic::{AssertUnwindSafe, catch_unwind};
use tempfile::TempDir;

fn id<T>(
    value: &str,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value.to_owned()).unwrap()
}

fn session_descriptor() -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
        ),
        "{\"temperature\":0}",
    )
    .unwrap()
}

#[test]
fn background_process_task_lifecycle_is_durable_and_reopen_is_unknown() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-process.db");
    let session_id = id("background-process-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let cas_root = path.with_file_name("background-process.db.cas");
    journal.bind_cas_root(&cas_root).unwrap();
    let output_store = journal.tool_output_store(&cas_root).unwrap();

    let task = journal
        .prepare_background_process_task(&BackgroundProcessTaskSpec {
            task_id: "task-opaque".to_owned(),
            turn_id: "turn-1".to_owned(),
            attempt_id: "attempt-1".to_owned(),
            tool_call_id: "tool-1".to_owned(),
            effect_id: "effect-1".to_owned(),
            intent_digest: "intent-1".to_owned(),
            program: "watch".to_owned(),
            cwd: Some("src".to_owned()),
            sandbox_level: "strong".to_owned(),
            filesystem_scope: "workspace".to_owned(),
            network_scope: "denied".to_owned(),
            timeout_ms: 120_000,
        })
        .unwrap();
    assert_eq!(task.state, BackgroundProcessTaskState::Starting);
    assert!(!task.ready);

    let task = journal
        .mark_background_process_task_ready("task-opaque")
        .unwrap();
    assert_eq!(task.state, BackgroundProcessTaskState::Running);
    assert!(task.ready);
    let task = journal
        .mark_background_process_task_stop_requested("task-opaque")
        .unwrap();
    assert_eq!(task.state, BackgroundProcessTaskState::StopRequested);
    let stdout_reference = output_store
        .publish(ToolOutputStream::Stdout, b"watch output", 12, 0)
        .unwrap();
    let task = journal
        .record_background_process_task_terminal(
            "task-opaque",
            BackgroundProcessTaskState::Cancelled,
            Some(r#"{"state":"cancelled"}"#),
            &[stdout_reference],
        )
        .unwrap();
    assert_eq!(task.state, BackgroundProcessTaskState::Cancelled);
    assert!(task.state.is_terminal());

    journal
        .prepare_background_process_task(&BackgroundProcessTaskSpec {
            task_id: "task-reopen".to_owned(),
            turn_id: "turn-2".to_owned(),
            attempt_id: "attempt-2".to_owned(),
            tool_call_id: "tool-2".to_owned(),
            effect_id: "effect-2".to_owned(),
            intent_digest: "intent-2".to_owned(),
            program: "build".to_owned(),
            cwd: None,
            sandbox_level: "strong".to_owned(),
            filesystem_scope: "workspace".to_owned(),
            network_scope: "denied".to_owned(),
            timeout_ms: 120_000,
        })
        .unwrap();
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    reopened.bind_cas_root(&cas_root).unwrap();
    let reopened_output = reopened.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        reopened_output
            .read_background("task-opaque", ToolOutputStream::Stdout, 0, 64)
            .unwrap()
            .bytes,
        b"watch output"
    );
    assert_eq!(
        reopened
            .mark_nonterminal_background_process_tasks_unknown("owner closed")
            .unwrap(),
        1
    );
    assert_eq!(
        reopened
            .background_process_task("task-reopen")
            .unwrap()
            .state,
        BackgroundProcessTaskState::OutcomeUnknown
    );
    assert!(
        !reopened
            .background_process_task("task-reopen")
            .unwrap()
            .ready
    );
    assert_eq!(
        reopened
            .background_process_task("task-opaque")
            .unwrap()
            .state,
        BackgroundProcessTaskState::Cancelled
    );
}

#[test]
fn background_process_timeout_zero_and_maximum_round_trip_without_truncation() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-process-timeouts.db");
    let session_id = id("background-timeout-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let spec = |task_id: &str, timeout_ms| BackgroundProcessTaskSpec {
        task_id: task_id.to_owned(),
        turn_id: format!("turn-{task_id}"),
        attempt_id: format!("attempt-{task_id}"),
        tool_call_id: format!("tool-{task_id}"),
        effect_id: format!("effect-{task_id}"),
        intent_digest: format!("intent-{task_id}"),
        program: "watch".to_owned(),
        cwd: None,
        sandbox_level: "strong".to_owned(),
        filesystem_scope: "workspace".to_owned(),
        network_scope: "denied".to_owned(),
        timeout_ms,
    };

    journal
        .prepare_background_process_task(&spec("task-no-deadline", 0))
        .unwrap();
    journal
        .prepare_background_process_task(&spec(
            "task-maximum-deadline",
            MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS,
        ))
        .unwrap();
    assert!(matches!(
        journal.prepare_background_process_task(&spec(
            "task-over-maximum-deadline",
            MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS + 1,
        )),
        Err(SqliteJournalError::BackgroundTaskConflict { .. })
    ));

    let sql_check = rusqlite::Connection::open(&path).unwrap();
    assert!(matches!(
        sql_check.execute(
            "UPDATE background_process_tasks SET timeout_ms = ?1 WHERE task_id = ?2",
            rusqlite::params![
                i64::try_from(MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS + 1).unwrap(),
                "task-maximum-deadline"
            ],
        ),
        Err(rusqlite::Error::SqliteFailure(_, _))
    ));
    drop(sql_check);
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(
        reopened
            .background_process_task("task-no-deadline")
            .unwrap()
            .timeout_ms,
        0
    );
    assert_eq!(
        reopened
            .background_process_task("task-maximum-deadline")
            .unwrap()
            .timeout_ms,
        MAX_BACKGROUND_PROCESS_TIMEOUT_MILLISECONDS
    );
}

#[test]
fn background_output_queries_preserve_empty_and_unavailable_facts() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-process-output.db");
    let session_id = id("background-process-output-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let cas_root = path.with_file_name("background-process-output.db.cas");
    journal.bind_cas_root(&cas_root).unwrap();
    let output_store = journal.tool_output_store(&cas_root).unwrap();

    let spec = |task_id: &str| BackgroundProcessTaskSpec {
        task_id: task_id.to_owned(),
        turn_id: format!("turn-{task_id}"),
        attempt_id: format!("attempt-{task_id}"),
        tool_call_id: format!("tool-{task_id}"),
        effect_id: format!("effect-{task_id}"),
        intent_digest: format!("intent-{task_id}"),
        program: "printf".to_owned(),
        cwd: None,
        sandbox_level: "strong".to_owned(),
        filesystem_scope: "workspace".to_owned(),
        network_scope: "denied".to_owned(),
        timeout_ms: 120_000,
    };

    journal
        .prepare_background_process_task(&spec("task-empty"))
        .unwrap();
    journal
        .record_background_process_task_terminal(
            "task-empty",
            BackgroundProcessTaskState::Exited,
            Some(
                r#"{"state":"exited","exit_code":0,"stdout_retained_bytes":0,"stdout_omitted_bytes":0,"stderr_retained_bytes":0,"stderr_omitted_bytes":0}"#,
            ),
            &[],
        )
        .unwrap();
    let empty = output_store
        .read_background("task-empty", ToolOutputStream::Stdout, 0, 64)
        .unwrap();
    assert!(empty.bytes.is_empty());
    assert_eq!(empty.stored_bytes, 0);
    assert!(matches!(
        output_store.read_background("task-empty", ToolOutputStream::Stdout, 1, 64),
        Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
            offset: 1,
            addressable_bytes: 0
        })
    ));
    assert!(matches!(
        output_store.read_background("missing-task", ToolOutputStream::Stdout, 0, 64),
        Err(SqliteJournalError::BackgroundTaskNotFound { .. })
    ));

    journal
        .prepare_background_process_task(&spec("task-unavailable"))
        .unwrap();
    journal
        .record_background_process_task_terminal(
            "task-unavailable",
            BackgroundProcessTaskState::Exited,
            Some(
                r#"{"state":"exited","exit_code":7,"stdout_retained_bytes":12,"stdout_omitted_bytes":4,"output_unavailable":["stdout"]}"#,
            ),
            &[],
        )
        .unwrap();
    assert!(matches!(
        output_store.read_background("task-unavailable", ToolOutputStream::Stdout, 0, 64),
        Err(SqliteJournalError::BackgroundTaskOutputUnavailable { .. })
    ));
    assert!(!journal.has_unknown_background_process_tasks().unwrap());
    journal
        .prepare_background_process_task(&spec("task-unknown"))
        .unwrap();
    journal
        .record_background_process_task_terminal(
            "task-unknown",
            BackgroundProcessTaskState::OutcomeUnknown,
            Some(r#"{"state":"outcome_unknown"}"#),
            &[],
        )
        .unwrap();
    assert!(journal.has_unknown_background_process_tasks().unwrap());
}

#[test]
fn background_output_pages_keep_absolute_positions_across_the_retained_gap() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-absolute-output.db");
    let session_id = id("background-absolute-output-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let cas_root = path.with_file_name("background-absolute-output.db.cas");
    journal.bind_cas_root(&cas_root).unwrap();
    let output_store = journal.tool_output_store(&cas_root).unwrap();

    journal
        .prepare_background_process_task(&BackgroundProcessTaskSpec {
            task_id: "task-absolute-output".to_owned(),
            turn_id: "turn-absolute-output".to_owned(),
            attempt_id: "attempt-absolute-output".to_owned(),
            tool_call_id: "tool-absolute-output".to_owned(),
            effect_id: "effect-absolute-output".to_owned(),
            intent_digest: "intent-absolute-output".to_owned(),
            program: "watch".to_owned(),
            cwd: None,
            sandbox_level: "strong".to_owned(),
            filesystem_scope: "workspace".to_owned(),
            network_scope: "denied".to_owned(),
            timeout_ms: 120_000,
        })
        .unwrap();
    let output = output_store
        .publish(ToolOutputStream::Stdout, b"012389AB", 4, 4)
        .unwrap();
    journal
        .record_background_process_task_terminal(
            "task-absolute-output",
            BackgroundProcessTaskState::Exited,
            Some(r#"{"state":"exited","stdout_retained_bytes":8,"stdout_omitted_bytes":4}"#),
            &[output],
        )
        .unwrap();

    let page = output_store
        .read_background("task-absolute-output", ToolOutputStream::Stdout, 2, 2)
        .unwrap();
    assert_eq!(page.bytes, b"23");
    assert_eq!(page.offset, 2);
    assert_eq!(page.stored_bytes, 8);
    assert_eq!(page.head_bytes, 4);
    assert_eq!(page.unavailable_bytes, 4);
    assert_eq!(page.next_offset, Some(8));

    let stale_cursor = output_store
        .read_background("task-absolute-output", ToolOutputStream::Stdout, 6, 2)
        .unwrap();
    assert!(stale_cursor.bytes.is_empty());
    assert_eq!(stale_cursor.offset, 6);
    assert_eq!(stale_cursor.head_bytes, 4);
    assert_eq!(stale_cursor.unavailable_bytes, 4);
    assert_eq!(stale_cursor.next_offset, Some(8));

    let tail = output_store
        .read_background("task-absolute-output", ToolOutputStream::Stdout, 8, 2)
        .unwrap();
    assert_eq!(tail.bytes, b"89");
    assert_eq!(tail.offset, 8);
    assert_eq!(tail.next_offset, Some(10));
    let tail_end = output_store
        .read_background("task-absolute-output", ToolOutputStream::Stdout, 10, 2)
        .unwrap();
    assert_eq!(tail_end.bytes, b"AB");
    assert_eq!(tail_end.next_offset, None);

    let eof = output_store
        .read_background("task-absolute-output", ToolOutputStream::Stdout, 12, 2)
        .unwrap();
    assert!(eof.bytes.is_empty());
    assert_eq!(eof.next_offset, None);
    assert!(matches!(
        output_store.read_background("task-absolute-output", ToolOutputStream::Stdout, 13, 2),
        Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
            offset: 13,
            addressable_bytes: 12
        })
    ));
}

#[test]
fn unknown_background_task_lookup_uses_session_scoped_partial_index() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-task-index.db");
    let session_id = id("background-task-index-session", SessionId::new);
    let _journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let connection = Connection::open(&path).unwrap();
    let mut statement = connection
        .prepare(
            "EXPLAIN QUERY PLAN SELECT EXISTS(
                 SELECT 1
                 FROM background_process_tasks
                 WHERE session_id = ?1 AND state = 'outcome_unknown'
             )",
        )
        .unwrap();
    let plan = statement
        .query_map([session_id.as_str()], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("background_process_tasks_unknown_by_session")),
        "{plan:?}"
    );
}

#[test]
fn background_task_effect_identity_is_scoped_by_attempt() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-process-attempts.db");
    let session_id = id("background-process-attempts-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();

    let spec = |task_id: &str, attempt_id: &str| BackgroundProcessTaskSpec {
        task_id: task_id.to_owned(),
        turn_id: "turn-retry".to_owned(),
        attempt_id: attempt_id.to_owned(),
        tool_call_id: "tool-retry".to_owned(),
        effect_id: "effect-retry".to_owned(),
        intent_digest: "intent-retry".to_owned(),
        program: "watch".to_owned(),
        cwd: None,
        sandbox_level: "strong".to_owned(),
        filesystem_scope: "workspace".to_owned(),
        network_scope: "denied".to_owned(),
        timeout_ms: 120_000,
    };

    journal
        .prepare_background_process_task(&spec("task-attempt-1", "attempt-1"))
        .unwrap();
    journal
        .prepare_background_process_task(&spec("task-attempt-2", "attempt-2"))
        .unwrap();
    assert!(matches!(
        journal.prepare_background_process_task(&spec("task-attempt-1-duplicate", "attempt-1")),
        Err(SqliteJournalError::BackgroundTaskConflict { .. })
    ));
}

#[test]
fn background_research_task_commit_barrier_and_live_capacity_are_durable() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-research-commit.db");
    let session_id = id("background-research-commit-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let spec = |task_id: &str| BackgroundResearchTaskSpec {
        task_id: task_id.to_owned(),
        child_session_id: format!("research-{task_id}"),
        turn_id: format!("turn-{task_id}"),
        attempt_id: format!("attempt-{task_id}"),
        tool_call_id: format!("tool-{task_id}"),
        effect_id: format!("effect-{task_id}"),
        intent_digest: format!("intent-{task_id}"),
        objective: "Inspect one bounded code path".to_owned(),
        model: "fixture-model".to_owned(),
        effort: Some("high".to_owned()),
    };
    let first = spec("research-first");
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::BeforeCommit {
            panic!("simulated research launch pre-commit crash");
        }
    });
    let result = catch_unwind(AssertUnwindSafe(|| {
        journal.prepare_background_research_task(&first)
    }));
    assert!(result.is_err());
    assert!(journal.list_background_research_tasks().unwrap().is_empty());

    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("simulated research launch acknowledgement loss");
        }
    });
    let result = catch_unwind(AssertUnwindSafe(|| {
        journal.prepare_background_research_task(&first)
    }));
    assert!(result.is_err());
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    let persisted = reopened.background_research_task(&first.task_id).unwrap();
    assert_eq!(persisted.state, BackgroundResearchTaskState::Running);
    assert_eq!(persisted.child_session_id, first.child_session_id);
    assert_eq!(persisted.attempt_id, first.attempt_id);
    assert_eq!(persisted.effect_id, first.effect_id);
    assert_eq!(persisted.intent_digest, first.intent_digest);

    reopened.set_commit_observer(|_| {});
    for index in 1..MAX_BACKGROUND_RESEARCH_TASKS {
        reopened
            .prepare_background_research_task(&spec(&format!("research-{index}")))
            .unwrap();
    }
    assert!(matches!(
        reopened.prepare_background_research_task(&spec("research-at-cap")),
        Err(SqliteJournalError::BackgroundResearchTaskCapacity {
            maximum: MAX_BACKGROUND_RESEARCH_TASKS
        })
    ));
    let summary = format!("s{}", "\u{0001}".repeat(8 * 1024 - 1));
    let terminal = serde_json::json!({
        "state": "completed",
        "outcome": "Applied",
        "summary": summary,
        "model_requests": 8,
        "tool_calls": 5,
        "usage": (0..8).map(|index| serde_json::json!({
            "input_tokens": index + 1,
            "output_tokens": index + 2,
            "total_tokens": index + 3,
            "source": "provider_reported",
            "finality": "final"
        })).collect::<Vec<_>>()
    })
    .to_string();
    assert!(terminal.len() > 16 * 1024);
    reopened
        .record_background_research_task_terminal(
            &first.task_id,
            BackgroundResearchTaskState::Completed,
            &terminal,
        )
        .unwrap();
    let settled = reopened.background_research_task(&first.task_id).unwrap();
    let settled_json: serde_json::Value =
        serde_json::from_str(settled.terminal_json.as_deref().unwrap()).unwrap();
    assert_eq!(settled_json["summary"], summary);
    reopened
        .prepare_background_research_task(&spec("research-after-settlement"))
        .unwrap();
}

fn research_task_spec(task_id: &str, child_session_id: &str) -> BackgroundResearchTaskSpec {
    BackgroundResearchTaskSpec {
        task_id: task_id.to_owned(),
        child_session_id: child_session_id.to_owned(),
        turn_id: format!("turn-{task_id}"),
        attempt_id: format!("attempt-{task_id}"),
        tool_call_id: format!("tool-{task_id}"),
        effect_id: format!("effect-{task_id}"),
        intent_digest: format!("intent-{task_id}"),
        objective: format!("Investigate {task_id}"),
        model: "fixture-model".to_owned(),
        effort: Some("high".to_owned()),
    }
}

#[test]
fn background_research_prepare_busy_before_commit_is_a_known_failure() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("research-prepare-busy.db");
    let session_id = id("research-prepare-busy", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let first = research_task_spec("busy-first", "research-same-child");
    journal.prepare_background_research_task(&first).unwrap();
    let original = journal
        .record_background_research_task_terminal(
            &first.task_id,
            BackgroundResearchTaskState::Completed,
            r#"{"state":"completed","summary":"earlier result"}"#,
        )
        .unwrap();
    let next = research_task_spec("busy-next", "research-same-child");
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let result = journal.prepare_background_research_task(&next);
    assert!(matches!(result, Err(SqliteJournalError::Busy { .. })));
    writer.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(
        journal.background_research_task(&next.task_id),
        Err(SqliteJournalError::BackgroundResearchTaskNotFound { .. })
    ));
    assert_eq!(
        journal.background_research_task(&first.task_id).unwrap(),
        original
    );
}

#[test]
fn background_research_postcommit_read_failure_reports_unknown_acknowledgement() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("research-prepare-ack.db");
    let session_id = id("research-prepare-ack", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let first = research_task_spec("ack-first", "research-same-child");
    journal.prepare_background_research_task(&first).unwrap();
    let original = journal
        .record_background_research_task_terminal(
            &first.task_id,
            BackgroundResearchTaskState::Completed,
            r#"{"state":"completed","summary":"earlier result"}"#,
        )
        .unwrap();
    let next = research_task_spec("ack-next", "research-same-child");
    let fault_path = path.clone();
    journal.set_commit_observer(move |stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            Connection::open(&fault_path)
                .unwrap()
                .execute_batch(
                    "ALTER TABLE background_research_tasks RENAME TO research_ack_unavailable",
                )
                .unwrap();
        }
    });
    let result = journal.prepare_background_research_task(&next);
    assert!(matches!(
        result,
        Err(SqliteJournalError::BackgroundResearchTaskCommitOutcomeUnknown {
            ref task_id, ref detail,
        }) if task_id == &next.task_id && detail.contains("committed task could not be read")
    ));
    let raw = Connection::open(&path).unwrap();
    let committed: i64 = raw
        .query_row(
            "SELECT count(*) FROM research_ack_unavailable WHERE task_id = ?1 AND state = 'running'",
            [&next.task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        committed, 1,
        "the task committed before its acknowledgement failed"
    );
    raw.execute_batch("ALTER TABLE research_ack_unavailable RENAME TO background_research_tasks")
        .unwrap();
    journal.set_commit_observer(|_| {});
    assert_eq!(
        journal.background_research_task(&first.task_id).unwrap(),
        original
    );
    assert_eq!(
        journal
            .background_research_task(&next.task_id)
            .unwrap()
            .state,
        BackgroundResearchTaskState::Running
    );
}

#[test]
fn background_research_known_terminal_releases_child_and_preserves_task_identity() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("research-known-terminals.db");
    let session_id = id("research-known-terminals-parent", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    let child = "research-shared-child";
    let first = research_task_spec("first", child);
    journal.prepare_background_research_task(&first).unwrap();
    let original = journal
        .record_background_research_task_terminal(
            &first.task_id,
            BackgroundResearchTaskState::Completed,
            r#"{"summary":"first result","usage":[{"total_tokens":11}]}"#,
        )
        .unwrap();

    assert!(matches!(
        journal.prepare_background_research_task(&first),
        Err(SqliteJournalError::BackgroundResearchTaskConflict { .. })
    ));
    let mut duplicate_effect = research_task_spec("duplicate-effect", child);
    duplicate_effect.attempt_id = first.attempt_id.clone();
    duplicate_effect.effect_id = first.effect_id.clone();
    assert!(matches!(
        journal.prepare_background_research_task(&duplicate_effect),
        Err(SqliteJournalError::BackgroundResearchTaskConflict { .. })
    ));

    let mut second = research_task_spec("second", child);
    second.effect_id = first.effect_id.clone();
    let admitted = journal.prepare_background_research_task(&second).unwrap();
    assert_eq!(admitted.state, BackgroundResearchTaskState::Running);
    assert_eq!(admitted.terminal_json, None);
    let second_terminal = r#"{"summary":"second result","usage":[{"total_tokens":29}]}"#;
    let settled = journal
        .record_background_research_task_terminal(
            &second.task_id,
            BackgroundResearchTaskState::Completed,
            second_terminal,
        )
        .unwrap();
    assert_eq!(settled.terminal_json.as_deref(), Some(second_terminal));
    assert_eq!(
        journal.background_research_task(&first.task_id).unwrap(),
        original
    );
    assert!(matches!(
        journal.record_background_research_task_terminal(
            &first.task_id,
            BackgroundResearchTaskState::Completed,
            second_terminal,
        ),
        Err(SqliteJournalError::BackgroundResearchTaskConflict { .. })
    ));

    for (task_id, state) in [
        ("cancelled", BackgroundResearchTaskState::Cancelled),
        ("timed-out", BackgroundResearchTaskState::TimedOut),
        ("failed", BackgroundResearchTaskState::Failed),
    ] {
        let spec = research_task_spec(task_id, child);
        journal.prepare_background_research_task(&spec).unwrap();
        journal
            .record_background_research_task_terminal(&spec.task_id, state, "{}")
            .unwrap();
    }
    journal
        .prepare_background_research_task(&research_task_spec("after-failed", child))
        .unwrap();
    assert_eq!(
        journal.background_research_task(&first.task_id).unwrap(),
        original
    );
    assert_eq!(
        journal.background_research_task(&second.task_id).unwrap(),
        settled
    );
}

#[test]
fn background_research_reopen_marks_unstarted_follow_up_unknown_without_reusing_old_turn() {
    let directory = TempDir::new().unwrap();
    let parent_path = directory.path().join("research-parent.db");
    let child_path = directory.path().join("research-child.db");
    let parent_id = id("research-reopen-parent", SessionId::new);
    let child_id = id("research-reopen-child", SessionId::new);
    let mut child = SqliteRuntimeJournal::create(&child_path, child_id.clone()).unwrap();
    child
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    commit_completed_exchange(&mut child, "old-research");
    assert_eq!(
        child.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let old_child_projection = child.projection().clone();
    let old_child_records = child.records().len();
    drop(child);

    let mut parent = SqliteRuntimeJournal::create(&parent_path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let first = research_task_spec("first", child_id.as_str());
    parent.prepare_background_research_task(&first).unwrap();
    let original = parent
        .record_background_research_task_terminal(
            &first.task_id,
            BackgroundResearchTaskState::Completed,
            r#"{"summary":"old result","usage":[{"total_tokens":11}]}"#,
        )
        .unwrap();

    let stopping = research_task_spec("stopping", child_id.as_str());
    parent.prepare_background_research_task(&stopping).unwrap();
    let collision = research_task_spec("collision", child_id.as_str());
    assert!(matches!(
        parent.prepare_background_research_task(&collision),
        Err(SqliteJournalError::BackgroundResearchTaskConflict { .. })
    ));
    assert_eq!(
        parent
            .mark_background_research_task_stop_requested(&stopping.task_id)
            .unwrap()
            .state,
        BackgroundResearchTaskState::StopRequested
    );
    assert!(matches!(
        parent.prepare_background_research_task(&collision),
        Err(SqliteJournalError::BackgroundResearchTaskConflict { .. })
    ));
    let cancelled = parent
        .record_background_research_task_terminal(
            &stopping.task_id,
            BackgroundResearchTaskState::Cancelled,
            r#"{"state":"cancelled"}"#,
        )
        .unwrap();

    let follow_up = research_task_spec("unstarted", child_id.as_str());
    let admitted = parent.prepare_background_research_task(&follow_up).unwrap();
    assert_eq!(admitted.state, BackgroundResearchTaskState::Running);
    assert_eq!(admitted.terminal_json, None);
    drop(parent);

    let child = SqliteRuntimeJournal::open(&child_path, child_id.clone()).unwrap();
    assert_eq!(child.projection(), &old_child_projection);
    assert_eq!(child.records().len(), old_child_records);
    drop(child);
    let mut parent = SqliteRuntimeJournal::open(&parent_path, parent_id.clone()).unwrap();
    assert_eq!(
        parent.background_research_task(&follow_up.task_id).unwrap(),
        admitted
    );
    let goals = SessionGoalStore::open(&parent_path).unwrap();
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (1, 0));
    parent
        .mark_nonterminal_background_research_tasks_unknown("owner reopened")
        .unwrap();
    let unknown = parent.background_research_task(&follow_up.task_id).unwrap();
    assert_eq!(unknown.state, BackgroundResearchTaskState::OutcomeUnknown);
    let evidence: serde_json::Value =
        serde_json::from_str(unknown.terminal_json.as_deref().unwrap()).unwrap();
    assert_eq!(evidence["state"], "outcome_unknown");
    assert_eq!(evidence["reason"], "owner reopened");
    assert!(evidence.get("summary").is_none());
    assert!(evidence.get("usage").is_none());
    assert_eq!(goals.background_counts_for(&parent_id).unwrap(), (0, 1));
    assert_eq!(
        parent.background_research_task(&first.task_id).unwrap(),
        original
    );
    assert_eq!(
        parent.background_research_task(&stopping.task_id).unwrap(),
        cancelled
    );
    assert!(matches!(
        parent.prepare_background_research_task(&collision),
        Err(SqliteJournalError::BackgroundResearchTaskConflict { .. })
    ));
    drop(goals);
    drop(parent);

    let mut reopened = SqliteRuntimeJournal::open(&parent_path, parent_id.clone()).unwrap();
    reopened
        .mark_nonterminal_background_research_tasks_unknown("owner reopened again")
        .unwrap();
    assert_eq!(
        reopened.background_research_task(&first.task_id).unwrap(),
        original
    );
    assert_eq!(
        reopened
            .background_research_task(&stopping.task_id)
            .unwrap(),
        cancelled
    );
    assert_eq!(
        reopened
            .background_research_task(&follow_up.task_id)
            .unwrap(),
        unknown
    );
    drop(reopened);

    let refs = SqliteRuntimeJournal::current_child_references(&parent_path).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].parent_session_id, parent_id);
    assert_eq!(refs[0].child_session_id, child_id);
    let scope = SqliteRuntimeJournal::delete_scope(&parent_path, &parent_id).unwrap();
    assert_eq!(scope.selected_child_refs, refs);
    assert!(scope.unresolved.iter().any(|entry| {
        entry.kind == codepursuit_storage::DeleteUnresolvedKind::BackgroundResearch
            && entry.count == 1
    }));
}

#[test]
fn background_task_commit_observer_preserves_start_and_ready_boundaries() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("background-process-commit.db");
    let session_id = id("background-process-commit-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let spec = BackgroundProcessTaskSpec {
        task_id: "task-commit-boundary".to_owned(),
        turn_id: "turn-commit-boundary".to_owned(),
        attempt_id: "attempt-commit-boundary".to_owned(),
        tool_call_id: "tool-commit-boundary".to_owned(),
        effect_id: "effect-commit-boundary".to_owned(),
        intent_digest: "intent-commit-boundary".to_owned(),
        program: "watch".to_owned(),
        cwd: None,
        sandbox_level: "strong".to_owned(),
        filesystem_scope: "workspace".to_owned(),
        network_scope: "denied".to_owned(),
        timeout_ms: 120_000,
    };
    journal.prepare_background_process_task(&spec).unwrap();
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::BeforeCommit {
            panic!("simulated task pre-commit crash");
        }
    });
    let result = catch_unwind(AssertUnwindSafe(|| {
        journal.mark_background_process_task_ready(&spec.task_id)
    }));
    assert!(result.is_err());
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    let task = reopened.background_process_task(&spec.task_id).unwrap();
    assert_eq!(task.state, BackgroundProcessTaskState::Starting);
    assert!(!task.ready);
    reopened.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("simulated task acknowledgement loss");
        }
    });
    let result = catch_unwind(AssertUnwindSafe(|| {
        reopened.mark_background_process_task_ready(&spec.task_id)
    }));
    assert!(result.is_err());
    drop(reopened);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    let task = reopened.background_process_task(&spec.task_id).unwrap();
    assert_eq!(task.state, BackgroundProcessTaskState::Running);
    assert!(task.ready);
}

#[test]
fn durable_follow_up_queue_reopen_and_atomic_head_consumption() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("follow-up-queue.db");
    let session_id = id("follow-up-queue-session", SessionId::new);
    let turn_id = id("follow-up-queue-turn", TurnId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let first = journal
        .enqueue_follow_up(
            "first queued input".to_owned(),
            vec![InputAttachmentSelection::lines(
                InputAttachmentPath::new("notes.txt").unwrap(),
                InputAttachmentLineRange::new(2, 3).unwrap(),
                Sha256Digest::from_bytes([9; 32]),
            )],
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let second = journal
        .enqueue_follow_up(
            "second queued input".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::Guidance,
        )
        .unwrap();
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(reopened.follow_up_queue().unwrap().len(), 2);
    assert_eq!(reopened.follow_up_queue().unwrap()[0], first);
    let stale_reduction = reduce(
        reopened.projection(),
        ReducerCommand {
            expected_revision: reopened.projection().revision(),
            action: ReducerAction::StartTurn {
                turn_id: id("stale-queue-turn", TurnId::new),
            },
        },
    )
    .unwrap();
    let stale = reopened.commit_start_turn(
        id("stale-queue-command", CommandId::new),
        Revision(0),
        stale_reduction,
        Vec::new(),
        Some(&InputConsumption::Queue {
            queue_id: second.queue_id.clone(),
        }),
    );
    assert!(matches!(
        stale,
        Err(SqliteJournalError::FollowUpQueueStale { .. })
    ));
    assert_eq!(reopened.follow_up_queue().unwrap().len(), 2);

    let (revision_reduction, revision_ledger) = start_turn(
        reopened.projection(),
        &id("revision-queue-turn", TurnId::new),
        &first.input,
    );
    let revision_conflict = reopened.commit_start_turn(
        id("revision-queue-command", CommandId::new),
        Revision(1),
        revision_reduction,
        revision_ledger,
        Some(&InputConsumption::Queue {
            queue_id: first.queue_id.clone(),
        }),
    );
    assert!(matches!(
        revision_conflict,
        Err(SqliteJournalError::RevisionConflict { .. })
    ));
    assert_eq!(reopened.follow_up_queue().unwrap().len(), 2);

    let (reduction, ledger) = start_turn(reopened.projection(), &turn_id, &first.input);
    reopened
        .commit_start_turn(
            id("follow-up-queue-start", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Queue {
                queue_id: first.queue_id.clone(),
            }),
        )
        .unwrap();
    assert_eq!(reopened.follow_up_queue().unwrap(), vec![second.clone()]);
    assert_eq!(reopened.projection().revision(), Revision(1));
    assert_eq!(reopened.follow_up_queue().unwrap(), vec![second]);
}

#[test]
fn durable_follow_up_queue_prioritizes_by_id_across_reopen() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("prioritize.db");
    let cas_root = directory.path().join("prioritize.db.cas");
    let session_id = id("prioritize", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let blob = MutationBlobInput::new(
        b"saved constraint".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    journal.publish_input_attachment(&cas_root, &blob).unwrap();
    let selection =
        InputAttachmentSelection::whole_file(InputAttachmentPath::new("notes.txt").unwrap());
    let captured =
        InputAttachment::new(selection.path().clone(), blob.reference().clone()).unwrap();
    let enqueue = |journal: &mut SqliteRuntimeJournal, input: &str| {
        journal
            .enqueue_follow_up(
                input.to_owned(),
                vec![],
                vec![],
                FollowUpQueueKind::FollowUp,
            )
            .unwrap()
    };
    let first = enqueue(&mut journal, "same text");
    let withdrawn = enqueue(&mut journal, "withdraw this");
    let second = enqueue(&mut journal, "keep next");
    let priority = journal
        .enqueue_follow_up(
            first.input.clone(),
            vec![selection],
            vec![captured],
            FollowUpQueueKind::Guidance,
        )
        .unwrap();
    let last = enqueue(&mut journal, "keep last");
    journal.recall_follow_up(&withdrawn.queue_id).unwrap();
    assert!(matches!(
        journal.prioritize_follow_up(&withdrawn.queue_id),
        Err(SqliteJournalError::FollowUpQueueNotFound { queue_id }) if queue_id == withdrawn.queue_id
    ));
    assert_eq!(
        journal.follow_up_queue().unwrap(),
        [
            first.clone(),
            second.clone(),
            priority.clone(),
            last.clone()
        ]
    );

    let (reduction, ledger) = start_turn(
        journal.projection(),
        &id("old-head", TurnId::new),
        &first.input,
    );
    journal.prioritize_follow_up(&priority.queue_id).unwrap();
    journal.prioritize_follow_up(&priority.queue_id).unwrap();
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(matches!(
        reopened.commit_start_turn(
            id("consume-old-head", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Queue { queue_id: first.queue_id.clone() }),
        ),
        Err(SqliteJournalError::FollowUpQueueStale { queue_id }) if queue_id == first.queue_id
    ));
    assert_eq!(reopened.projection().revision(), Revision(0));
    assert_eq!(
        reopened.follow_up_queue().unwrap(),
        [priority, first, second, last]
    );
}

#[test]
fn durable_follow_up_queue_priority_is_atomic_at_commit() {
    use codepursuit_storage::SqliteCommitStage;
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("prioritize-commit.db");
    let session_id = id("prioritize-commit", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let first = journal
        .enqueue_follow_up(
            "first".to_owned(),
            vec![],
            vec![],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let second = journal
        .enqueue_follow_up(
            "second".to_owned(),
            vec![],
            vec![],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    for stage in [
        SqliteCommitStage::BeforeCommit,
        SqliteCommitStage::AfterCommitBeforeAcknowledge,
    ] {
        journal.set_commit_observer(move |current| {
            if current == stage {
                panic!("interrupted priority change");
            }
        });
        assert!(
            catch_unwind(AssertUnwindSafe(
                || journal.prioritize_follow_up(&second.queue_id)
            ))
            .is_err()
        );
        drop(journal);
        journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
        let queue = journal.follow_up_queue().unwrap();
        if stage == SqliteCommitStage::BeforeCommit {
            assert_eq!(queue, [first.clone(), second.clone()]);
        } else {
            assert_eq!(queue, [second.clone(), first.clone()]);
        }
    }
}

#[test]
fn queued_input_acceptance_survives_consumption_reopen_and_backup() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("consumed-queue.db");
    let session_id = id("consumed-queue-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let queued = journal
        .enqueue_follow_up(
            "accepted queued input".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    assert!(!journal.queued_input_accepted(&queued.queue_id).unwrap());
    let turn_id = id("consumed-queue-turn", TurnId::new);
    let command_id = id("consumed-queue-command", CommandId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &queued.input);
    journal
        .commit_start_turn(
            command_id.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Queue {
                queue_id: queued.queue_id.clone(),
            }),
        )
        .unwrap();
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert!(
        reopened
            .follow_up_queue_entry(&queued.queue_id)
            .unwrap()
            .is_none()
    );
    assert!(reopened.queued_input_accepted(&queued.queue_id).unwrap());
    assert!(
        reopened
            .user_input_accepted(&command_id, &turn_id, Some(&queued.queue_id))
            .unwrap()
    );
    assert!(!reopened.queued_input_accepted("missing-queue").unwrap());
    drop(reopened);
    let other =
        SqliteRuntimeJournal::create_in_database(&path, id("other-queue-session", SessionId::new))
            .unwrap();
    assert!(!other.queued_input_accepted(&queued.queue_id).unwrap());
    drop(other);

    let backup = directory.path().join("consumed-queue-backup.db");
    codepursuit_storage::backup_database(&path, &backup).unwrap();
    let copied = SqliteRuntimeJournal::open(&backup, session_id.clone()).unwrap();
    assert!(copied.queued_input_accepted(&queued.queue_id).unwrap());
    drop(copied);
    let connection = Connection::open(&backup).unwrap();
    let mut statement = connection
        .prepare(
            "EXPLAIN QUERY PLAN SELECT command.command_id, event.turn_id
         FROM runtime_commands AS command
         JOIN execution_events AS event
           ON event.session_id = command.session_id
          AND event.command_id = command.command_id AND event.ordinal = 0
         WHERE command.session_id = ?1 AND command.started_queue_id = ?2",
        )
        .unwrap();
    let plan = statement
        .query_map(params![session_id.as_str(), queued.queue_id], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("runtime_commands_by_started_queue")),
        "{plan:?}"
    );
    assert!(
        plan.iter().all(|line| !line.starts_with("SCAN ")),
        "{plan:?}"
    );
}

#[test]
fn follow_up_captured_attachment_survives_reopen_and_is_cas_reachable() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("follow-up-captured.db");
    let cas_root = directory.path().join("follow-up-captured.db.cas");
    let session_id = id("follow-up-captured-session", SessionId::new);
    let bytes = b"line one\ncaptured line\n";
    let blob =
        MutationBlobInput::new(bytes.to_vec(), "text/plain", CasSensitivity::Workspace).unwrap();
    let source_path = InputAttachmentPath::new("notes.txt").unwrap();
    let range = InputAttachmentLineRange::new(2, 2).unwrap();
    let selection = InputAttachmentSelection::lines(
        source_path.clone(),
        range,
        blob.reference().digest().clone(),
    );
    let captured =
        InputAttachment::new_with_range(source_path, Some(range), blob.reference().clone())
            .unwrap();

    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal.publish_input_attachment(&cas_root, &blob).unwrap();
    journal
        .check_follow_up_queue_admission(
            "keep this captured excerpt",
            std::slice::from_ref(&selection),
            std::slice::from_ref(&captured),
        )
        .unwrap();
    let queued = journal
        .enqueue_follow_up(
            "keep this captured excerpt".to_owned(),
            vec![selection.clone()],
            vec![captured.clone()],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    let loaded = reopened.follow_up_queue().unwrap();
    assert_eq!(loaded, vec![queued.clone()]);
    let report = reopened.startup_recovery_report(&cas_root).unwrap();
    assert!(report.orphan_blobs.is_empty());
    assert_eq!(
        reopened.read_cas_blob(&cas_root, captured.blob()).unwrap(),
        bytes
    );

    let recalled = reopened
        .recall_follow_up(&queued.queue_id)
        .unwrap()
        .unwrap();
    assert_eq!(recalled.attachments, vec![selection]);
    assert_eq!(recalled.captured_attachments, vec![captured.clone()]);
    assert_eq!(
        reopened.read_cas_blob(&cas_root, captured.blob()).unwrap(),
        bytes
    );
}

#[test]
fn durable_follow_up_queue_precommit_and_ack_loss_are_atomic() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("follow-up-queue-crash.db");
    let session_id = id("follow-up-queue-crash-session", SessionId::new);
    let turn_id = id("follow-up-queue-crash-turn", TurnId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let item = journal
        .enqueue_follow_up(
            "queued crash input".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &item.input);
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::BeforeCommit {
            panic!("simulated pre-commit crash");
        }
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        journal.commit_start_turn(
            id("precommit-queue-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Queue {
                queue_id: item.queue_id.clone(),
            }),
        )
    }));
    assert!(result.is_err());
    drop(journal);
    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(reopened.follow_up_queue().unwrap(), vec![item.clone()]);
    assert!(!reopened.queued_input_accepted(&item.queue_id).unwrap());

    let turn_id = id("follow-up-queue-ack-turn", TurnId::new);
    let (reduction, ledger) = start_turn(reopened.projection(), &turn_id, &item.input);
    reopened.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("simulated acknowledgement loss");
        }
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        reopened.commit_start_turn(
            id("ackloss-queue-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Queue {
                queue_id: item.queue_id.clone(),
            }),
        )
    }));
    assert!(result.is_err());
    drop(reopened);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(reopened.follow_up_queue().unwrap().is_empty());
    assert_eq!(reopened.projection().revision(), Revision(1));
    assert!(reopened.queued_input_accepted(&item.queue_id).unwrap());
}

#[test]
fn versioned_composer_save_roundtrips_selections_and_checks_identity() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("versioned-composer.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("versioned-composer-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let text = "before 选择🙂 after";
    let material = journal
        .create_input_material(&cas_root, "source", text)
        .unwrap();
    let selection = InputAttachmentSelection::material(
        InputAttachmentPath::material("source", 1).unwrap(),
        material.source_blob.clone(),
        text.find('选').unwrap()..text.find(" after").unwrap(),
    )
    .unwrap();
    selection.validate_material_text(text).unwrap();
    let draft = SessionInputDraft {
        version: 5,
        input: "draft with selections".to_owned(),
        attachments: vec![
            InputAttachmentSelection::lines(
                InputAttachmentPath::new("src/main.rs").unwrap(),
                InputAttachmentLineRange::new(2, 3).unwrap(),
                Sha256Digest::from_bytes([7; 32]),
            ),
            InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("personal:skills/example/SKILL.md").unwrap(),
            ),
            InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("/tmp/local-notes.txt").unwrap(),
            ),
            selection,
        ],
    };
    journal.save_versioned_input_draft(&draft).unwrap();
    journal.save_versioned_input_draft(&draft).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft.clone()));
    assert_eq!(journal.input_draft_version().unwrap(), 5);

    let mut different_text = draft.clone();
    different_text.input.push('!');
    let mut different_selections = draft.clone();
    different_selections.attachments.clear();
    let mut older = draft.clone();
    older.version -= 1;
    for conflict in [&different_text, &different_selections, &older] {
        assert!(matches!(
            journal.save_versioned_input_draft(conflict),
            Err(SqliteJournalError::InputVersionConflict { .. })
        ));
    }
    assert_eq!(journal.input_draft().unwrap(), Some(draft.clone()));

    let mut edited = draft;
    edited.version += 1;
    edited.input.push('!');
    journal.save_versioned_input_draft(&edited).unwrap();
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(edited));
    assert_eq!(
        reopened
            .read_cas_blob(&cas_root, &material.source_blob)
            .unwrap(),
        text.as_bytes()
    );
}

#[test]
fn versioned_composer_save_does_not_write_recovered_inputs() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("composer-recovery-isolation.db");
    let session_id = id("composer-recovery-isolation-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let initial = SessionInputDraft {
        version: 1,
        input: "original".to_owned(),
        attachments: Vec::new(),
    };
    let mut first = rejected_input("recovered-one", "recovered-command-one", "first");
    first.version = 4;
    let mut second = rejected_input("recovered-two", "recovered-command-two", "second");
    second.version = 2;
    let recovered = vec![first, second];
    journal.save_input_snapshot(&initial, &recovered).unwrap();
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER composer_no_recovery_insert BEFORE INSERT ON recovered_inputs
             BEGIN SELECT RAISE(ABORT, 'composer wrote recovery'); END;
         CREATE TRIGGER composer_no_recovery_update BEFORE UPDATE ON recovered_inputs
             BEGIN SELECT RAISE(ABORT, 'composer wrote recovery'); END;
         CREATE TRIGGER composer_no_recovery_delete BEFORE DELETE ON recovered_inputs
             BEGIN SELECT RAISE(ABORT, 'composer wrote recovery'); END;",
    )
    .unwrap();
    let edited = SessionInputDraft {
        version: 2,
        input: "edited independently".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_versioned_input_draft(&edited).unwrap();
    journal.save_versioned_input_draft(&edited).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap(), recovered);
    assert_eq!(journal.input_draft().unwrap(), Some(edited.clone()));
    raw.execute_batch(
        "DROP TRIGGER composer_no_recovery_insert;
         DROP TRIGGER composer_no_recovery_update;
         DROP TRIGGER composer_no_recovery_delete;",
    )
    .unwrap();
    drop(raw);
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(edited));
    assert_eq!(reopened.recovered_inputs().unwrap(), recovered);
}

#[test]
fn versioned_composer_save_cannot_revive_an_accepted_version() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("composer-accepted-tombstone.db");
    let session_id = id("composer-accepted-tombstone-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let saved = SessionInputDraft {
        version: 5,
        input: "older saved draft".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_versioned_input_draft(&saved).unwrap();
    let submitted = SessionInputDraft {
        version: 6,
        input: "edited and submitted".to_owned(),
        attachments: Vec::new(),
    };
    let turn_id = id("composer-tombstone-turn", TurnId::new);
    let command_id = id("composer-tombstone-command", CommandId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &submitted.input);
    journal
        .commit_start_turn(
            command_id.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Composer {
                version: submitted.version,
            }),
        )
        .unwrap();
    drop(journal);
    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(
        reopened
            .user_input_accepted(&command_id, &turn_id, None)
            .unwrap()
    );
    assert_eq!(reopened.input_draft().unwrap(), None);
    assert_eq!(reopened.input_draft_version().unwrap(), 6);
    for stale in [&saved, &submitted] {
        assert!(matches!(
            reopened.save_versioned_input_draft(stale),
            Err(SqliteJournalError::InputVersionConflict { .. })
        ));
    }
    assert_eq!(reopened.input_draft().unwrap(), None);
    let next = SessionInputDraft {
        version: 7,
        input: "a new edit".to_owned(),
        attachments: Vec::new(),
    };
    reopened.save_versioned_input_draft(&next).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(next));
}

#[test]
fn versioned_composer_commit_error_is_typed_unknown_and_retryable() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("composer-commit-error.db");
    let session_id = id("composer-commit-error-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    let original = SessionInputDraft {
        version: 1,
        input: "original".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_versioned_input_draft(&original).unwrap();
    let draft = SessionInputDraft {
        version: 2,
        input: "retry this edit".to_owned(),
        attachments: Vec::new(),
    };
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TABLE composer_test_parent(id INTEGER PRIMARY KEY);
         CREATE TABLE composer_test_child(id INTEGER REFERENCES composer_test_parent(id)
             DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER composer_fail_commit AFTER UPDATE ON session_input_drafts
             BEGIN INSERT INTO composer_test_child(id) VALUES (1); END;",
    )
    .unwrap();
    let error = journal.save_versioned_input_draft(&draft).unwrap_err();
    assert!(matches!(
        error,
        SqliteJournalError::SessionInputDraftOutcomeUnknown {
            operation: "save composer",
            detail,
        } if detail.contains("FOREIGN KEY constraint failed")
    ));
    assert_eq!(journal.input_draft().unwrap(), Some(original));
    raw.execute_batch(
        "DROP TRIGGER composer_fail_commit;
         DROP TABLE composer_test_child;
         DROP TABLE composer_test_parent;",
    )
    .unwrap();
    journal.save_versioned_input_draft(&draft).unwrap();
    journal.save_versioned_input_draft(&draft).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft));
}

#[test]
fn versioned_composer_commit_observer_covers_rollback_and_lost_ack() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("composer-commit-observer.db");
    let session_id = id("composer-commit-observer-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let draft = SessionInputDraft {
        version: 3,
        input: "save once".to_owned(),
        attachments: Vec::new(),
    };
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::BeforeCommit {
            panic!("before composer commit");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.save_versioned_input_draft(&draft)
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(journal.input_draft().unwrap(), None);
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("composer commit acknowledgement lost");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.save_versioned_input_draft(&draft)
        ))
        .is_err()
    );
    drop(journal);
    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(draft.clone()));
    reopened.save_versioned_input_draft(&draft).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(draft));
}

#[test]
fn session_input_draft_roundtrips_replaces_attachment_only_and_clears() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session-input-draft.db");
    let session_id = id("session-input-draft-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), None);

    let original = SessionInputDraft {
        version: 1,
        input: "unsent question".to_owned(),
        attachments: vec![InputAttachmentSelection::lines(
            InputAttachmentPath::new("src/main.rs").unwrap(),
            InputAttachmentLineRange::new(3, 8).unwrap(),
            Sha256Digest::from_bytes([7; 32]),
        )],
    };
    journal
        .save_input_draft(original.input.clone(), original.attachments.clone())
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(original.clone()));
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(original));

    let attachment_only = SessionInputDraft {
        version: 2,
        input: String::new(),
        attachments: vec![InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("notes.txt").unwrap(),
        )],
    };
    reopened
        .save_input_draft(
            attachment_only.input.clone(),
            attachment_only.attachments.clone(),
        )
        .unwrap();
    drop(reopened);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(attachment_only));
    let replacement = SessionInputDraft {
        version: 3,
        input: "replacement text".to_owned(),
        attachments: Vec::new(),
    };
    reopened
        .save_input_draft(replacement.input.clone(), replacement.attachments.clone())
        .unwrap();
    assert_eq!(reopened.input_draft().unwrap(), Some(replacement.clone()));
    assert!(matches!(
        reopened.save_input_draft("x".repeat(64 * 1024 + 1), Vec::new()),
        Err(SqliteJournalError::SessionInputDraftContentTooLarge { .. })
    ));
    let long_path = InputAttachmentPath::new(format!("/{}", "a".repeat(255))).unwrap();
    let attachment_count = MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES / long_path.as_str().len() + 1;
    let attachment_only = vec![InputAttachmentSelection::whole_file(long_path); attachment_count];
    assert!(matches!(
        reopened.save_input_draft(String::new(), attachment_only),
        Err(SqliteJournalError::SessionInputDraftContentTooLarge {
            maximum: MAX_FOLLOW_UP_QUEUE_CONTENT_BYTES
        })
    ));
    assert_eq!(reopened.input_draft().unwrap(), Some(replacement));

    reopened
        .save_input_draft(String::new(), Vec::new())
        .unwrap();
    assert_eq!(reopened.input_draft().unwrap(), None);
    drop(reopened);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), None);
}

#[test]
fn only_explicit_input_sources_consume_their_saved_version() {
    let directory = TempDir::new().unwrap();

    let direct_path = directory.path().join("direct-user-start.db");
    let direct_id = id("direct-user-start-session", SessionId::new);
    let mut direct = SqliteRuntimeJournal::create(&direct_path, direct_id).unwrap();
    direct
        .save_input_draft("saved before direct start".to_owned(), Vec::new())
        .unwrap();
    let direct_turn = id("direct-user-start-turn", TurnId::new);
    let (reduction, ledger) = start_turn(direct.projection(), &direct_turn, "accepted input");
    direct
        .commit_start_turn(
            id("direct-user-start-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            None,
        )
        .unwrap();
    assert_eq!(
        direct.input_draft().unwrap().unwrap().input,
        "saved before direct start"
    );

    let exact_path = directory.path().join("exact-user-start.db");
    let mut exact =
        SqliteRuntimeJournal::create(&exact_path, id("exact-user-session", SessionId::new))
            .unwrap();
    exact
        .save_input_draft("submitted draft".to_owned(), Vec::new())
        .unwrap();
    let exact_turn = id("exact-user-turn", TurnId::new);
    let (reduction, ledger) = start_turn(exact.projection(), &exact_turn, "submitted draft");
    exact
        .commit_start_turn(
            id("exact-user-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Composer { version: 1 }),
        )
        .unwrap();
    assert_eq!(exact.input_draft().unwrap(), None);

    let queued_path = directory.path().join("queued-start.db");
    let queued_id = id("queued-start-session", SessionId::new);
    let mut queued = SqliteRuntimeJournal::create(&queued_path, queued_id).unwrap();
    queued
        .save_input_draft("unrelated composer".to_owned(), Vec::new())
        .unwrap();
    let queued_input = queued
        .enqueue_follow_up(
            "queued start input".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let queued_turn = id("queued-start-turn", TurnId::new);
    let (reduction, ledger) = start_turn(queued.projection(), &queued_turn, &queued_input.input);
    queued
        .commit_start_turn(
            id("queued-start-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Queue {
                queue_id: queued_input.queue_id.clone(),
            }),
        )
        .unwrap();
    assert_eq!(
        queued.input_draft().unwrap().unwrap().input,
        "unrelated composer"
    );

    let goal_path = directory.path().join("goal-start.db");
    let goal_id = id("goal-start-session", SessionId::new);
    let mut goal = SqliteRuntimeJournal::create(&goal_path, goal_id).unwrap();
    goal.save_input_draft("unrelated composer".to_owned(), Vec::new())
        .unwrap();
    let goal_turn = id("goal-start-turn", TurnId::new);
    let reduction = reduce(
        goal.projection(),
        ReducerCommand {
            expected_revision: goal.projection().revision(),
            action: ReducerAction::StartTurn {
                turn_id: goal_turn.clone(),
            },
        },
    )
    .unwrap();
    goal.commit_start_turn(
        id("goal-start-command", CommandId::new),
        Revision(0),
        reduction,
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: goal_turn,
            source: codepursuit_core::TurnInputSource::Goal,
            input: "goal continuation".to_owned(),
            attachments: Vec::new(),
        }],
        None,
    )
    .unwrap();
    assert_eq!(
        goal.input_draft().unwrap().unwrap().input,
        "unrelated composer"
    );

    let guidance_path = directory.path().join("in-turn-guidance.db");
    let guidance_id = id("in-turn-guidance-session", SessionId::new);
    let mut guidance = SqliteRuntimeJournal::create(&guidance_path, guidance_id).unwrap();
    let guidance_turn = id("in-turn-guidance-turn", TurnId::new);
    let (reduction, ledger) = start_turn(guidance.projection(), &guidance_turn, "initial input");
    guidance
        .commit_start_turn(
            id("in-turn-guidance-initial-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            None,
        )
        .unwrap();
    guidance
        .save_input_draft("unrelated composer".to_owned(), Vec::new())
        .unwrap();
    let guidance_attempt = id("in-turn-guidance-attempt", ModelAttemptId::new);
    let reduction = reduce(
        guidance.projection(),
        ReducerCommand {
            expected_revision: guidance.projection().revision(),
            action: ReducerAction::AcceptTurnInputAndStartModelAttempt {
                turn_id: guidance_turn.clone(),
                attempt_id: guidance_attempt,
            },
        },
    )
    .unwrap();
    guidance
        .commit(
            id("in-turn-guidance-command", CommandId::new),
            guidance.projection().revision(),
            reduction,
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: guidance_turn,
                source: codepursuit_core::TurnInputSource::User,
                input: "guidance accepted in existing turn".to_owned(),
                attachments: Vec::new(),
            }],
        )
        .unwrap();
    assert_eq!(
        guidance.input_draft().unwrap().unwrap().input,
        "unrelated composer"
    );
}

fn rejected_input(recovery_id: &str, command: &str, text: &str) -> RecoveredInput {
    RecoveredInput {
        recovery_id: recovery_id.to_owned(),
        version: 1,
        input: text.to_owned(),
        attachments: Vec::new(),
        captured_attachments: Vec::new(),
        state: RecoveredInputState::Rejected,
        attempt: InputAttempt::Guidance {
            command_id: id(command, CommandId::new),
            turn_id: id("original-guidance-turn", TurnId::new),
        },
        reason: Some("queue full".to_owned()),
    }
}

fn recovery_edit(original: &RecoveredInput, text: &str) -> RecoveryEditSnapshot {
    RecoveryEditSnapshot {
        recovery_id: original.recovery_id.clone(),
        base_version: original.version,
        edit_version: 1,
        input: text.to_owned(),
        attachments: Vec::new(),
    }
}

fn pending_submission(attempt: InputAttempt, source: Option<InputConsumption>) -> InputSubmission {
    InputSubmission {
        attempt,
        source,
        state: RecoveredInputState::Pending,
        reason: None,
        captured_attachments: Vec::new(),
    }
}

fn publish_fixed_image(
    journal: &mut SqliteRuntimeJournal,
    cas_root: &std::path::Path,
    label: &str,
) -> (InputAttachmentSelection, InputAttachment) {
    // Storage preserves references; PNG decoding belongs to the input adapter.
    let publish = |journal: &mut SqliteRuntimeJournal, suffix: &str| {
        let blob = MutationBlobInput::new(
            [
                b"\x89PNG\0\xff".as_slice(),
                label.as_bytes(),
                suffix.as_bytes(),
            ]
            .concat(),
            "image/png",
            CasSensitivity::Sensitive,
        )
        .unwrap();
        journal.publish_input_attachment(cas_root, &blob).unwrap()
    };
    let original_blob = publish(journal, "original");
    let result_blob = publish(journal, "result");
    let origin = InputImageOrigin {
        original_blob,
        original_width: 8,
        original_height: 6,
        transform: Some(InputImageTransformV1 {
            crop: Some(InputImageCropV1 {
                x: 2,
                y: 1,
                width: 4,
                height: 4,
            }),
            fit: Some(InputImageFitV1 {
                max_width: 2,
                max_height: 2,
            }),
        }),
        result_width: 2,
        result_height: 2,
    };
    let path = InputAttachmentPath::new(
        cas_root
            .parent()
            .unwrap()
            .join(format!("{label}.png"))
            .to_str()
            .unwrap(),
    )
    .unwrap();
    (
        InputAttachmentSelection::fixed_image(path.clone(), result_blob.clone(), origin.clone())
            .unwrap(),
        InputAttachment::new_fixed_image(path, result_blob, origin).unwrap(),
    )
}

#[test]
fn fixed_images_round_trip_all_input_holders_and_backup() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("fixed-images.db");
    let backup = directory.path().join("fixed-images-backup.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("fixed-images", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let mut images = Vec::new();
    for label in ["draft", "recovered", "edit", "pending", "queue"] {
        std::fs::write(directory.path().join(format!("{label}.png")), b"old file").unwrap();
        images.push(publish_fixed_image(&mut journal, &cas_root, label));
    }
    let draft = SessionInputDraft {
        version: 1,
        input: "draft".to_owned(),
        attachments: vec![images[0].0.clone()],
    };
    let mut recovered = rejected_input("fixed-recovered", "fixed-rejected", "recovered");
    recovered.attachments = vec![images[1].0.clone()];
    recovered.captured_attachments = vec![images[1].1.clone()];
    journal
        .save_input_snapshot(&draft, std::slice::from_ref(&recovered))
        .unwrap();
    let original = rejected_input("fixed-edit", "fixed-edit-command", "original");
    let mut edit = recovery_edit(&original, "edited");
    edit.attachments = vec![images[2].0.clone()];
    journal.save_recovery_edit(&original, &edit).unwrap();
    let mut pending = rejected_input("fixed-pending", "fixed-pending-command", "pending");
    pending.attachments = vec![images[3].0.clone()];
    let mut submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "fixed-queue-reservation".to_owned(),
        },
        None,
    );
    submission.captured_attachments = vec![images[3].1.clone()];
    journal.reserve_input(&pending, &submission).unwrap();
    let queued = journal
        .enqueue_follow_up(
            "queued".to_owned(),
            vec![images[4].0.clone()],
            vec![images[4].1.clone()],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    for label in ["draft", "recovered", "edit", "pending", "queue"] {
        let source = directory.path().join(format!("{label}.png"));
        std::fs::write(&source, b"changed file").unwrap();
        std::fs::remove_file(source).unwrap();
    }
    assert!(
        journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .is_empty()
    );
    backup_database(&database, &backup).unwrap();
    assert_eq!(
        validate_database_backup(&backup, &cas_root).unwrap().blobs,
        10
    );
    drop(journal);
    for path in [&database, &backup] {
        let restored = SqliteRuntimeJournal::open(path, session_id.clone()).unwrap();
        assert_eq!(restored.input_draft().unwrap(), Some(draft.clone()));
        assert_eq!(
            restored.recovered_input(&recovered.recovery_id).unwrap(),
            Some(recovered.clone())
        );
        assert_eq!(restored.recovery_edit().unwrap(), Some(edit.clone()));
        assert_eq!(
            restored
                .input_submission(&pending.recovery_id, pending.version)
                .unwrap(),
            Some(submission.clone())
        );
        let mut projected = pending.clone();
        projected.state = submission.state;
        projected.attempt = submission.attempt.clone();
        projected.reason = submission.reason.clone();
        projected.captured_attachments = submission.captured_attachments.clone();
        assert_eq!(
            restored.recovered_input(&pending.recovery_id).unwrap(),
            Some(projected)
        );
        assert_eq!(restored.follow_up_queue().unwrap(), vec![queued.clone()]);
        for (selection, captured) in &images {
            let (result, origin) = selection.fixed_image_source().unwrap();
            assert_eq!(captured.blob(), result);
            assert_eq!(captured.image_origin(), Some(origin));
            for blob in [result, &origin.original_blob] {
                assert_eq!(blob.sensitivity(), CasSensitivity::Sensitive);
                assert_eq!(
                    restored.read_cas_blob(&cas_root, blob).unwrap().len() as u64,
                    blob.size_bytes()
                );
            }
        }
    }
    let mut restored = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let recalled = restored
        .recall_follow_up(&queued.queue_id)
        .unwrap()
        .unwrap();
    let recalled_draft = SessionInputDraft {
        version: 2,
        input: recalled.input,
        attachments: recalled.attachments,
    };
    restored
        .save_versioned_input_draft(&recalled_draft)
        .unwrap();
    assert_eq!(restored.input_draft().unwrap(), Some(recalled_draft));
    assert_eq!(recalled.captured_attachments, vec![images[4].1.clone()]);
}

#[test]
fn fixed_image_reset_deduplicates_and_session_delete_preserves_other_owner() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("fixed-reset.db");
    let cas_root = directory.path().join("cas");
    let target_id = id("fixed-target", SessionId::new);
    let survivor_id = id("fixed-survivor", SessionId::new);
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.set_session_name(Some("shared name")).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let (selection, captured) = publish_fixed_image(&mut target, &cas_root, "shared");
    target
        .save_input_draft("target".to_owned(), vec![selection.clone()])
        .unwrap();
    let mut survivor =
        SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap();
    assert_eq!(survivor.session_name().unwrap(), None);
    survivor.set_session_name(Some("shared name")).unwrap();
    survivor
        .save_input_draft("survivor".to_owned(), vec![selection.clone()])
        .unwrap();
    drop(target);
    drop(survivor);
    let scope = SqliteRuntimeJournal::delete_scope(&database, &target_id).unwrap();
    assert!(scope.reclaimable_blobs.is_empty());
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    assert!(pending.cas_candidates.is_empty());
    let progress =
        SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
            .unwrap();
    assert!(!progress.pending);
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
    let mut survivor = SqliteRuntimeJournal::open(&database, survivor_id.clone()).unwrap();
    let catalog = SqliteRuntimeJournal::list_sessions(&database).unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].session_id(), &survivor_id);
    assert_eq!(catalog[0].name(), Some("shared name"));
    let origin = captured.image_origin().unwrap();
    for blob in [captured.blob(), &origin.original_blob] {
        survivor.read_cas_blob(&cas_root, blob).unwrap();
    }
    assert_eq!(
        validate_database_backup(&database, &cas_root)
            .unwrap()
            .blobs,
        2
    );
    let reset_origin = InputImageOrigin {
        transform: None,
        result_width: origin.original_width,
        result_height: origin.original_height,
        ..origin.clone()
    };
    let reset = InputAttachmentSelection::fixed_image(
        selection.path().clone(),
        origin.original_blob.clone(),
        reset_origin,
    )
    .unwrap();
    survivor
        .save_input_draft("reset".to_owned(), vec![reset.clone()])
        .unwrap();
    let reset_attachment = InputAttachment::new_fixed_image(
        reset.path().clone(),
        origin.original_blob.clone(),
        reset.fixed_image_source().unwrap().1.clone(),
    )
    .unwrap();
    let reset_queue = survivor
        .enqueue_follow_up(
            "reset queued".to_owned(),
            vec![reset.clone()],
            vec![reset_attachment],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    assert_eq!(
        validate_database_backup(&database, &cas_root)
            .unwrap()
            .blobs,
        1
    );
    let orphans = survivor
        .startup_recovery_report(&cas_root)
        .unwrap()
        .orphan_blobs;
    assert_eq!(orphans.len(), 1);
    assert_eq!(
        orphans[0].digest_sha256,
        captured.blob().digest().to_lower_hex()
    );
    drop(survivor);
    let survivor = SqliteRuntimeJournal::open(&database, survivor_id.clone()).unwrap();
    assert_eq!(
        survivor.input_draft().unwrap().unwrap().attachments,
        vec![reset]
    );
    assert_eq!(survivor.follow_up_queue().unwrap(), vec![reset_queue]);
    drop(survivor);
    let scope = SqliteRuntimeJournal::delete_scope(&database, &survivor_id).unwrap();
    assert_eq!(scope.reclaimable_blobs.len(), 1);
}

#[test]
fn fixed_image_save_commit_boundaries_preserve_database_ownership() {
    use codepursuit_storage::SqliteCommitStage;
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("fixed-commit.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("fixed-commit", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let (old, _) = publish_fixed_image(&mut journal, &cas_root, "source");
    let (_, original_origin) = old.fixed_image_source().unwrap();
    let mut new_origin = original_origin.clone();
    new_origin
        .transform
        .as_mut()
        .unwrap()
        .crop
        .as_mut()
        .unwrap()
        .x = 0;
    let new_result = journal
        .publish_input_attachment(
            &cas_root,
            &MutationBlobInput::new(
                b"\x89PNG\0\xffnew crop".to_vec(),
                "image/png",
                CasSensitivity::Sensitive,
            )
            .unwrap(),
        )
        .unwrap();
    let new =
        InputAttachmentSelection::fixed_image(old.path().clone(), new_result, new_origin).unwrap();
    let old_draft = SessionInputDraft {
        version: 1,
        input: "old".to_owned(),
        attachments: vec![old.clone()],
    };
    let candidate = SessionInputDraft {
        version: 2,
        input: "new".to_owned(),
        attachments: vec![new.clone()],
    };
    journal.save_versioned_input_draft(&old_draft).unwrap();
    for stage in [
        SqliteCommitStage::BeforeCommit,
        SqliteCommitStage::AfterCommitBeforeAcknowledge,
    ] {
        journal.set_commit_observer(move |observed| {
            if observed == stage {
                panic!("fixed image save interruption");
            }
        });
        assert!(
            catch_unwind(AssertUnwindSafe(
                || journal.save_versioned_input_draft(&candidate)
            ))
            .is_err()
        );
        drop(journal);
        journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
        let (expected, orphaned) = if stage == SqliteCommitStage::BeforeCommit {
            (&old_draft, &new)
        } else {
            (&candidate, &old)
        };
        assert_eq!(journal.input_draft().unwrap().as_ref(), Some(expected));
        let orphans = journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs;
        let (blob, _) = orphaned.fixed_image_source().unwrap();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].digest_sha256, blob.digest().to_lower_hex());
        assert_eq!(
            validate_database_backup(&database, &cas_root)
                .unwrap()
                .blobs,
            2
        );
    }
    journal.save_versioned_input_draft(&candidate).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(candidate));
}

#[test]
fn fixed_image_stored_selection_and_capture_reject_unknown_origins() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("fixed-codec.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("fixed-codec", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let (selection, captured) = publish_fixed_image(&mut journal, &cas_root, "codec");
    journal
        .save_input_draft("draft".to_owned(), vec![selection.clone()])
        .unwrap();
    journal
        .enqueue_follow_up(
            "queue".to_owned(),
            vec![selection],
            vec![captured],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let raw = Connection::open(&database).unwrap();
    for (table, captured) in [("session_input_drafts", false), ("follow_up_queue", true)] {
        let sql = format!("SELECT attachments_json FROM {table} WHERE session_id = ?1");
        let original: String = raw
            .query_row(&sql, [session_id.as_str()], |row| row.get(0))
            .unwrap();
        let update = format!("UPDATE {table} SET attachments_json = ?1 WHERE session_id = ?2");
        for violation in ["unknown_kind", "unknown_transform_field", "zero_dimension"] {
            let mut payload: serde_json::Value = serde_json::from_str(&original).unwrap();
            let attachment = if captured {
                &mut payload["captured"][0]
            } else {
                &mut payload[0]
            };
            let origin = &mut attachment["image_origin"];
            match violation {
                "unknown_kind" => origin["kind"] = serde_json::json!("png_v2"),
                "unknown_transform_field" => {
                    origin["transform"]["rotation"] = serde_json::json!(90)
                }
                _ => origin["result_width"] = serde_json::json!(0),
            }
            raw.execute(&update, params![payload.to_string(), session_id.as_str()])
                .unwrap();
            assert!(
                SqliteRuntimeJournal::open(&database, session_id.clone()).is_err(),
                "{table}: {violation}",
            );
        }
        raw.execute(&update, params![original, session_id.as_str()])
            .unwrap();
    }
    assert!(journal.input_draft().unwrap().is_some());
    assert_eq!(journal.follow_up_queue().unwrap().len(), 1);
}

#[test]
fn reservation_sources_transfer_only_the_declared_input_version() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reservation-sources.db");
    let session_id = id("reservation-sources", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let draft = SessionInputDraft {
        version: 5,
        input: "draft five".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_versioned_input_draft(&draft).unwrap();
    let none = rejected_input("none-id", "none-old", "independent");
    let none_submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "none-q".to_owned(),
        },
        None,
    );
    let none_consumption = journal.reserve_input(&none, &none_submission).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft.clone()));
    journal
        .enqueue_follow_up_with_id(
            "none-q".to_owned(),
            none.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&none_consumption),
        )
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft.clone()));

    let composer = rejected_input("composer-id", "composer-old", "draft five");
    let composer_submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "composer-q".to_owned(),
        },
        Some(InputConsumption::Composer { version: 5 }),
    );
    let composer_consumption = journal
        .reserve_input(&composer, &composer_submission)
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), None);
    assert_eq!(journal.input_draft_version().unwrap(), 5);
    assert_eq!(
        journal
            .reserve_input(&composer, &composer_submission)
            .unwrap(),
        composer_consumption
    );
    let newer = SessionInputDraft {
        version: 6,
        input: "newer draft".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_versioned_input_draft(&newer).unwrap();
    journal
        .enqueue_follow_up_with_id(
            "composer-q".to_owned(),
            composer.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&composer_consumption),
        )
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(newer.clone()));
    let older = rejected_input("older-id", "older-old", "older");
    let older_submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "older-q".to_owned(),
        },
        Some(InputConsumption::Composer { version: 5 }),
    );
    journal.reserve_input(&older, &older_submission).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(newer));

    let original = rejected_input("recovery-id", "recovery-old", "recover this");
    let edit = recovery_edit(&original, "unsaved edit");
    journal.save_recovery_edit(&original, &edit).unwrap();
    let recovery_submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "recovery-q".to_owned(),
        },
        Some(InputConsumption::Recovery {
            recovery_id: original.recovery_id.clone(),
            version: original.version,
        }),
    );
    assert!(
        journal
            .reserve_input(&original, &recovery_submission)
            .is_err()
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    journal
        .cancel_recovery_edit(&original.recovery_id, original.version)
        .unwrap();
    let pending = journal
        .reserve_input(&original, &recovery_submission)
        .unwrap();
    assert!(
        journal
            .save_recovery_edit(&original, &recovery_edit(&original, "copy while pending"))
            .is_err()
    );
    assert!(
        journal
            .enqueue_follow_up_with_id(
                "legacy-q".to_owned(),
                original.input.clone(),
                Vec::new(),
                Vec::new(),
                FollowUpQueueKind::FollowUp,
                recovery_submission.source.as_ref()
            )
            .is_err()
    );
    journal
        .enqueue_follow_up_with_id(
            "recovery-q".to_owned(),
            original.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&pending),
        )
        .unwrap();
    assert!(
        journal
            .recovered_input(&original.recovery_id)
            .unwrap()
            .is_none()
    );
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(
        reopened
            .follow_up_queue_entry("recovery-q")
            .unwrap()
            .is_some()
    );
    assert_eq!(reopened.input_draft().unwrap().unwrap().version, 6);
}

#[test]
fn terminal_projection_survives_omitted_snapshots_and_can_be_edited() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("terminal-projection.db");
    let session_id = id("terminal-projection", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let draft = SessionInputDraft {
        version: 1,
        input: "draft".to_owned(),
        attachments: Vec::new(),
    };
    let original = rejected_input("terminal-id", "old-command", "original");
    journal
        .save_input_snapshot(&draft, std::slice::from_ref(&original))
        .unwrap();
    let raw = Connection::open(&path).unwrap();
    let canonical: String = raw
        .query_row(
            "SELECT payload_json FROM recovered_inputs WHERE recovery_id = 'terminal-id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "terminal-q".to_owned(),
        },
        Some(InputConsumption::Recovery {
            recovery_id: original.recovery_id.clone(),
            version: original.version,
        }),
    );
    journal.reserve_input(&original, &submission).unwrap();
    assert!(
        journal
            .save_recovery_edit(&original, &recovery_edit(&original, "blocked"))
            .is_err()
    );
    submission.state = RecoveredInputState::Unknown;
    submission.reason = Some("enqueue outcome unknown".to_owned());
    journal
        .update_input_submission(&original.recovery_id, original.version, &submission)
        .unwrap();
    let unknown = journal
        .recovered_input(&original.recovery_id)
        .unwrap()
        .unwrap();
    assert!(
        journal
            .save_recovery_edit(&unknown, &recovery_edit(&unknown, "blocked unknown"))
            .is_err()
    );
    let retry = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "premature-retry".to_owned(),
        },
        submission.source.clone(),
    );
    assert!(journal.reserve_input(&unknown, &retry).is_err());
    submission.state = RecoveredInputState::Rejected;
    submission.reason = Some("capture failed: file changed".to_owned());
    journal
        .update_input_submission(&original.recovery_id, original.version, &submission)
        .unwrap();
    let effective = journal
        .recovered_input(&original.recovery_id)
        .unwrap()
        .unwrap();
    assert_eq!(effective.version, original.version);
    assert_eq!(effective.input, original.input);
    assert_eq!(effective.attempt, submission.attempt);
    assert_eq!(effective.reason, submission.reason);
    journal.save_input_snapshot(&draft, &[]).unwrap();
    journal
        .save_input_snapshot(&draft, std::slice::from_ref(&effective))
        .unwrap();
    let still_canonical: String = raw
        .query_row(
            "SELECT payload_json FROM recovered_inputs WHERE recovery_id = 'terminal-id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(still_canonical, canonical);
    let edit = recovery_edit(&effective, "edited after failure");
    journal.save_recovery_edit(&effective, &edit).unwrap();
    let another = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "next-q".to_owned(),
        },
        submission.source.clone(),
    );
    assert!(journal.reserve_input(&effective, &another).is_err());
    let mut merged = effective.clone();
    merged.version += 1;
    merged.input = edit.input.clone();
    journal
        .save_input_snapshot(&draft, &[merged.clone()])
        .unwrap();
    assert_eq!(journal.recovery_edit().unwrap(), None);
    assert_eq!(
        journal
            .input_submission(&merged.recovery_id, merged.version)
            .unwrap(),
        None
    );
    drop(raw);
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.recovered_inputs().unwrap(), vec![merged]);
}

#[test]
fn full_recovery_collection_allows_same_id_reservation_and_counts_omitted_bindings() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reservation-capacity.db");
    let mut journal =
        SqliteRuntimeJournal::create(&path, id("reservation-capacity", SessionId::new)).unwrap();
    let draft = SessionInputDraft {
        version: 1,
        input: "draft".to_owned(),
        attachments: Vec::new(),
    };
    let recovered: Vec<_> = (0..MAX_RECOVERED_INPUTS)
        .map(|n| rejected_input(&format!("item-{n}"), &format!("old-{n}"), "old input"))
        .collect();
    journal.save_input_snapshot(&draft, &recovered).unwrap();
    let original = &recovered[0];
    let submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "capacity-q".to_owned(),
        },
        Some(InputConsumption::Recovery {
            recovery_id: original.recovery_id.clone(),
            version: original.version,
        }),
    );
    journal.reserve_input(original, &submission).unwrap();
    assert_eq!(
        journal.recovered_inputs().unwrap().len(),
        MAX_RECOVERED_INPUTS
    );
    let fresh: Vec<_> = (0..MAX_RECOVERED_INPUTS)
        .map(|n| {
            rejected_input(
                &format!("fresh-{n}"),
                &format!("fresh-command-{n}"),
                "fresh input",
            )
        })
        .collect();
    assert!(matches!(
        journal.save_input_snapshot(&draft, &fresh),
        Err(SqliteJournalError::RecoveredInputCapacity { .. })
    ));
    assert_eq!(
        journal.recovered_inputs().unwrap().len(),
        MAX_RECOVERED_INPUTS
    );
    journal.save_input_snapshot(&draft, &[]).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap().len(), 1);
    assert_eq!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap(),
        Some(submission)
    );
}

#[test]
fn replaced_submission_rejects_old_command_and_old_queue_consumers() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reservation-attempts.db");
    let session_id = id("reservation-attempts", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let original = rejected_input("turn-recovery", "old-guidance", "same text");
    let source = Some(InputConsumption::Recovery {
        recovery_id: original.recovery_id.clone(),
        version: original.version,
    });
    let old_command = id("command-a1", CommandId::new);
    let new_command = id("command-a2", CommandId::new);
    let old_turn = id("turn-a1", TurnId::new);
    let new_turn = id("turn-a2", TurnId::new);
    let mut old = pending_submission(
        InputAttempt::StartTurn {
            command_id: old_command.clone(),
            turn_id: old_turn.clone(),
        },
        source.clone(),
    );
    let pending = journal.reserve_input(&original, &old).unwrap();
    assert_eq!(journal.reserve_input(&original, &old).unwrap(), pending);
    old.state = RecoveredInputState::Rejected;
    old.reason = Some("first attempt rejected".to_owned());
    journal
        .update_input_submission(&original.recovery_id, original.version, &old)
        .unwrap();
    let mut rearmed = old.clone();
    rearmed.state = RecoveredInputState::Pending;
    rearmed.reason = None;
    assert!(journal.reserve_input(&original, &rearmed).is_err());
    let next = pending_submission(
        InputAttempt::StartTurn {
            command_id: new_command.clone(),
            turn_id: new_turn.clone(),
        },
        source.clone(),
    );
    assert_eq!(journal.reserve_input(&original, &next).unwrap(), pending);
    assert!(
        journal
            .update_input_submission(&original.recovery_id, original.version, &old)
            .is_err()
    );
    for (command, turn) in [
        (old_command.clone(), old_turn.clone()),
        (new_command.clone(), old_turn.clone()),
        (old_command.clone(), new_turn.clone()),
    ] {
        let (reduction, ledger) = start_turn(journal.projection(), &turn, &original.input);
        assert!(matches!(
            journal.commit_start_turn(command, Revision(0), reduction, ledger, Some(&pending)),
            Err(SqliteJournalError::InputVersionConflict { .. })
        ));
        assert_eq!(journal.projection().revision(), Revision(0));
    }
    let (reduction, ledger) = start_turn(journal.projection(), &new_turn, &original.input);
    assert_eq!(
        journal
            .commit_start_turn(
                new_command.clone(),
                Revision(0),
                reduction.clone(),
                ledger.clone(),
                Some(&pending)
            )
            .unwrap(),
        JournalCommit::Committed
    );
    assert_eq!(
        journal
            .commit_start_turn(
                new_command.clone(),
                Revision(0),
                reduction,
                ledger,
                Some(&pending)
            )
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    assert!(
        journal
            .user_input_accepted(&new_command, &new_turn, None)
            .unwrap()
    );
    assert!(
        journal
            .recovered_input(&original.recovery_id)
            .unwrap()
            .is_none()
    );

    let queued = rejected_input("queue-recovery", "old-queue-command", "queued text");
    let queue_source = Some(InputConsumption::Recovery {
        recovery_id: queued.recovery_id.clone(),
        version: queued.version,
    });
    let mut first = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "queue-a1".to_owned(),
        },
        queue_source.clone(),
    );
    let queue_pending = journal.reserve_input(&queued, &first).unwrap();
    first.state = RecoveredInputState::Rejected;
    first.reason = Some("queue full".to_owned());
    journal
        .update_input_submission(&queued.recovery_id, queued.version, &first)
        .unwrap();
    let second = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "queue-a2".to_owned(),
        },
        queue_source,
    );
    journal.reserve_input(&queued, &second).unwrap();
    assert!(
        journal
            .enqueue_follow_up_with_id(
                "queue-a1".to_owned(),
                queued.input.clone(),
                Vec::new(),
                Vec::new(),
                FollowUpQueueKind::FollowUp,
                Some(&queue_pending)
            )
            .is_err()
    );
    assert!(journal.follow_up_queue_entry("queue-a1").unwrap().is_none());
    assert_eq!(
        journal
            .input_submission(&queued.recovery_id, queued.version)
            .unwrap(),
        Some(second)
    );
    journal
        .enqueue_follow_up_with_id(
            "queue-a2".to_owned(),
            queued.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&queue_pending),
        )
        .unwrap();
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(
        reopened
            .follow_up_queue_entry("queue-a2")
            .unwrap()
            .is_some()
    );
    assert!(
        reopened
            .recovered_input(&queued.recovery_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn reservation_and_acceptance_commit_boundaries_preserve_their_real_outcomes() {
    use codepursuit_storage::SqliteCommitStage;
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reservation-commit.db");
    let session_id = id("reservation-commit", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let draft = SessionInputDraft {
        version: 9,
        input: "send this".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_versioned_input_draft(&draft).unwrap();
    let original = rejected_input("reserve-id", "old-command", &draft.input);
    let command = id("reserve-command", CommandId::new);
    let turn = id("reserve-turn", TurnId::new);
    let submission = pending_submission(
        InputAttempt::StartTurn {
            command_id: command.clone(),
            turn_id: turn.clone(),
        },
        Some(InputConsumption::Composer {
            version: draft.version,
        }),
    );
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("CREATE TABLE reserve_parent(id INTEGER PRIMARY KEY); CREATE TABLE reserve_child(id INTEGER REFERENCES reserve_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER reserve_commit_failure AFTER INSERT ON recovered_inputs BEGIN INSERT INTO reserve_child(id) VALUES (1); END;").unwrap();
    assert!(matches!(
        journal.reserve_input(&original, &submission),
        Err(SqliteJournalError::SessionInputDraftOutcomeUnknown {
            operation: "reserve input",
            ..
        })
    ));
    assert_eq!(journal.input_draft().unwrap(), Some(draft.clone()));
    assert!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap()
            .is_none()
    );
    raw.execute_batch("DROP TRIGGER reserve_commit_failure")
        .unwrap();
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("reservation before commit")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.reserve_input(&original, &submission)
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft));
    assert!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap()
            .is_none()
    );
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("reservation acknowledgement lost")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.reserve_input(&original, &submission)
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(journal.input_draft().unwrap(), None);
    assert_eq!(journal.input_draft_version().unwrap(), 9);
    assert_eq!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap(),
        Some(submission.clone())
    );
    let pending = journal.reserve_input(&original, &submission).unwrap();
    let (reduction, ledger) = start_turn(journal.projection(), &turn, &original.input);
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("acceptance before commit")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| journal.commit_start_turn(
            command.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&pending)
        )))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap(),
        Some(submission)
    );
    assert!(!journal.user_input_accepted(&command, &turn, None).unwrap());
    let (reduction, ledger) = start_turn(journal.projection(), &turn, &original.input);
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("acceptance acknowledgement lost")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| journal.commit_start_turn(
            command.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&pending)
        )))
        .is_err()
    );
    drop(journal);
    let journal = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(journal.user_input_accepted(&command, &turn, None).unwrap());
    assert!(
        journal
            .recovered_input(&original.recovery_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(journal.input_draft().unwrap(), None);
}

#[test]
fn pending_queue_commit_boundaries_and_guidance_promotion_use_the_real_consumer() {
    use codepursuit_storage::SqliteCommitStage;
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("pending-queue-guidance.db");
    let session_id = id("pending-queue-guidance", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let queued = rejected_input("queued-reservation", "queued-old", "queue me");
    let submission = pending_submission(
        InputAttempt::Enqueue {
            queue_id: "actual-queue".to_owned(),
        },
        None,
    );
    let pending = journal.reserve_input(&queued, &submission).unwrap();
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("queue before commit")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| journal.enqueue_follow_up_with_id(
            "actual-queue".to_owned(),
            queued.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&pending)
        )))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(
        journal
            .input_submission(&queued.recovery_id, queued.version)
            .unwrap(),
        Some(submission)
    );
    assert!(
        journal
            .follow_up_queue_entry("actual-queue")
            .unwrap()
            .is_none()
    );
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("queue acknowledgement lost")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| journal.enqueue_follow_up_with_id(
            "actual-queue".to_owned(),
            queued.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&pending)
        )))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert!(
        journal
            .follow_up_queue_entry("actual-queue")
            .unwrap()
            .is_some()
    );
    assert!(
        journal
            .recovered_input(&queued.recovery_id)
            .unwrap()
            .is_none()
    );
    let turn = id("guidance-consumer-turn", TurnId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn, "first");
    journal
        .commit_start_turn(
            id("guidance-initial-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            None,
        )
        .unwrap();
    let guidance = rejected_input("guidance-reservation", "guidance-old", "guide this turn");
    let command = id("guidance-actual-command", CommandId::new);
    let submission = pending_submission(
        InputAttempt::Guidance {
            command_id: command.clone(),
            turn_id: turn.clone(),
        },
        None,
    );
    let pending = journal.reserve_input(&guidance, &submission).unwrap();
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: ReducerAction::AcceptTurnInputAndStartModelAttempt {
                turn_id: turn.clone(),
                attempt_id: id("guidance-actual-attempt", ModelAttemptId::new),
            },
        },
    )
    .unwrap();
    let ledger = vec![SemanticLedgerEntry::UserInputAccepted {
        turn_id: turn.clone(),
        source: codepursuit_core::TurnInputSource::User,
        input: guidance.input.clone(),
        attachments: Vec::new(),
    }];
    assert!(
        journal
            .commit_start_turn(
                id("guidance-wrong-command", CommandId::new),
                revision,
                reduction.clone(),
                ledger.clone(),
                Some(&pending)
            )
            .is_err()
    );
    assert_eq!(
        journal
            .input_submission(&guidance.recovery_id, guidance.version)
            .unwrap(),
        Some(submission)
    );
    journal
        .commit_start_turn(command.clone(), revision, reduction, ledger, Some(&pending))
        .unwrap();
    assert!(journal.user_input_accepted(&command, &turn, None).unwrap());
    assert!(
        journal
            .recovered_input(&guidance.recovery_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn submission_source_codec_and_combined_record_budget_are_strict() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("submission-codec.db");
    let session_id = id("submission-codec", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let original = rejected_input("codec-id", "codec-old", "input");
    let attempt = InputAttempt::Enqueue {
        queue_id: "codec-q".to_owned(),
    };
    for source in [
        Some(InputConsumption::Queue {
            queue_id: "illegal".to_owned(),
        }),
        Some(InputConsumption::Pending {
            recovery_id: original.recovery_id.clone(),
            version: original.version,
        }),
        Some(InputConsumption::Recovery {
            recovery_id: "other".to_owned(),
            version: original.version,
        }),
    ] {
        assert!(
            journal
                .reserve_input(&original, &pending_submission(attempt.clone(), source))
                .is_err()
        );
    }
    let mut submission = pending_submission(attempt, None);
    journal.reserve_input(&original, &submission).unwrap();
    submission.state = RecoveredInputState::Rejected;
    submission.reason = Some("x".repeat(codepursuit_storage::MAX_RECOVERED_INPUT_BYTES));
    assert!(matches!(
        journal.update_input_submission(&original.recovery_id, original.version, &submission),
        Err(SqliteJournalError::RecoveredInputContentTooLarge { .. })
    ));
    assert_eq!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap()
            .unwrap()
            .state,
        RecoveredInputState::Pending
    );
    drop(journal);
    let raw = Connection::open(&path).unwrap();
    raw.execute("UPDATE recovered_inputs SET submission_json = replace(submission_json, '\"kind\":\"none\"', '\"kind\":\"queue\"') WHERE recovery_id = 'codec-id'", []).unwrap();
    drop(raw);
    assert!(SqliteRuntimeJournal::open(&path, session_id).is_err());
}

#[test]
fn local_shell_cannot_consume_a_pending_model_input() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("pending-local-shell.db");
    let session_id = id("pending-local-shell", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    let original = rejected_input("pending-shell-id", "old", "model input");
    let turn = id("pending-shell-turn", TurnId::new);
    let command = id("pending-shell-command", CommandId::new);
    let submission = pending_submission(
        InputAttempt::StartTurn {
            command_id: command.clone(),
            turn_id: turn.clone(),
        },
        None,
    );
    let pending = journal.reserve_input(&original, &submission).unwrap();
    let shell = LocalShellStartedPayload {
        turn_id: turn,
        command: "true".to_owned(),
        scope: LocalShellScope::Workspace,
    };
    assert!(matches!(
        journal.commit_local_shell_started_with_consumption(
            command,
            Revision(0),
            shell,
            Some(&pending)
        ),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    assert_eq!(journal.projection().revision(), Revision(0));
    assert_eq!(
        journal
            .input_submission(&original.recovery_id, original.version)
            .unwrap(),
        Some(submission)
    );
}

#[test]
fn recovery_edit_anchors_original_and_versions_only_the_copy() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-edit.db");
    let cas_root = directory.path().join("recovery-edit-cas");
    let session_id = id("recovery-edit-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let mut original = rejected_input("edit-original", "edit-command", "original text");
    original
        .attachments
        .push(InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("original.txt").unwrap(),
        ));
    let captured = MutationBlobInput::new(
        b"captured original".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    original.captured_attachments.push(
        InputAttachment::new(
            InputAttachmentPath::new("original.txt").unwrap(),
            journal
                .publish_input_attachment(&cas_root, &captured)
                .unwrap(),
        )
        .unwrap(),
    );
    let mut edit = recovery_edit(&original, "edited text");
    edit.attachments.push(InputAttachmentSelection::whole_file(
        InputAttachmentPath::new("edit.txt").unwrap(),
    ));
    journal.save_recovery_edit(&original, &edit).unwrap();
    assert_eq!(
        journal.recovered_input("edit-original").unwrap(),
        Some(original.clone())
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit.clone()));

    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER edit_no_canonical_update BEFORE UPDATE ON recovered_inputs
         BEGIN SELECT RAISE(ABORT, 'edit tick rewrote canonical'); END;
         CREATE TRIGGER edit_no_canonical_insert BEFORE INSERT ON recovered_inputs
         BEGIN SELECT RAISE(ABORT, 'edit tick inserted canonical'); END;",
    )
    .unwrap();
    journal.save_recovery_edit(&original, &edit).unwrap();
    let mut different = edit.clone();
    different.input.push('!');
    assert!(matches!(
        journal.save_recovery_edit(&original, &different),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    edit.edit_version = 2;
    edit.input.push('!');
    journal.save_recovery_edit(&original, &edit).unwrap();
    assert!(matches!(
        journal.save_recovery_edit(&original, &different),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    let mut wrong_original = original.clone();
    wrong_original.reason = Some("changed at the same version".to_owned());
    assert!(matches!(
        journal.save_recovery_edit(&wrong_original, &edit),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    let other = rejected_input("other", "other-command", "other");
    assert!(matches!(
        journal.save_recovery_edit(&other, &recovery_edit(&other, "other edit")),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    assert!(matches!(
        journal.cancel_recovery_edit("other", 1),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    drop(raw);
    drop(journal);
    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(
        reopened.recovered_input("edit-original").unwrap(),
        Some(original.clone())
    );
    assert_eq!(reopened.recovered_input("missing").unwrap(), None);
    assert_eq!(reopened.recovery_edit().unwrap(), Some(edit));
    reopened
        .cancel_recovery_edit(&original.recovery_id, original.version)
        .unwrap();
    reopened
        .cancel_recovery_edit(&original.recovery_id, original.version)
        .unwrap();
    assert_eq!(reopened.recovery_edit().unwrap(), None);
    assert_eq!(
        reopened.recovered_input(&original.recovery_id).unwrap(),
        Some(original)
    );
}

#[test]
fn recovery_edit_anchors_promoted_pending_guidance_and_respects_capacity() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-edit-promotion.db");
    let session_id = id("recovery-edit-promotion", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    let composer = SessionInputDraft {
        version: 1,
        input: "composer".to_owned(),
        attachments: Vec::new(),
    };
    let mut original = rejected_input("promoted", "promoted-command", "original guidance");
    original.state = RecoveredInputState::Pending;
    let mut items = vec![original.clone()];
    items.extend(
        (1..MAX_RECOVERED_INPUTS)
            .map(|n| rejected_input(&format!("recovery-{n}"), &format!("command-{n}"), "other")),
    );
    journal.save_input_snapshot(&composer, &items).unwrap();
    original.version += 1;
    original.state = RecoveredInputState::Rejected;
    original.reason = Some("Guidance was not applied before the Session closed.".to_owned());
    let mut edit = recovery_edit(&original, "edited guidance");
    edit.edit_version = 0;
    journal.save_recovery_edit(&original, &edit).unwrap();
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        Some(original.clone())
    );
    assert_eq!(
        journal.recovered_inputs().unwrap().len(),
        MAX_RECOVERED_INPUTS
    );
    journal
        .cancel_recovery_edit(&original.recovery_id, original.version)
        .unwrap();
    let new = rejected_input("overflow", "overflow-command", "extra");
    assert!(matches!(
        journal.save_recovery_edit(&new, &recovery_edit(&new, "extra edit")),
        Err(SqliteJournalError::RecoveredInputCapacity { .. })
    ));
    assert_eq!(journal.recovered_input("overflow").unwrap(), None);
    assert_eq!(journal.recovery_edit().unwrap(), None);
}

#[test]
fn recovery_edit_snapshot_and_direct_mutations_preserve_or_clear_matching_binding() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-edit-lifecycle.db");
    let session_id = id("recovery-edit-lifecycle", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    let composer = SessionInputDraft {
        version: 1,
        input: "composer".to_owned(),
        attachments: Vec::new(),
    };
    let mut original = rejected_input("bound", "bound-command", "canonical");
    let mut other = rejected_input("unrelated", "unrelated-command", "other");
    journal
        .save_input_snapshot(&composer, &[original.clone(), other.clone()])
        .unwrap();
    let edit = recovery_edit(&original, "copy");
    journal.save_recovery_edit(&original, &edit).unwrap();
    other.version += 1;
    other.input = "changed other".to_owned();
    journal
        .save_input_snapshot(&composer, &[original.clone(), other.clone()])
        .unwrap();
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit.clone()));
    assert!(
        !journal
            .delete_recovered_input(&original.recovery_id, original.version + 1)
            .unwrap()
    );
    assert!(
        journal
            .delete_recovered_input(&other.recovery_id, other.version)
            .unwrap()
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    original.version += 1;
    original.input = "direct update".to_owned();
    assert!(
        journal
            .update_recovered_input(original.version - 1, &original)
            .unwrap()
    );
    assert_eq!(journal.recovery_edit().unwrap(), None);
    let edit = recovery_edit(&original, "merged copy");
    journal.save_recovery_edit(&original, &edit).unwrap();
    original.version += 1;
    original.input = edit.input;
    journal
        .save_input_snapshot(&composer, &[original.clone()])
        .unwrap();
    assert_eq!(journal.recovery_edit().unwrap(), None);
    let edit = recovery_edit(&original, "delete copy");
    journal.save_recovery_edit(&original, &edit).unwrap();
    assert!(
        journal
            .delete_recovered_input(&original.recovery_id, original.version)
            .unwrap()
    );
    assert_eq!(journal.recovery_edit().unwrap(), None);
}

#[test]
fn recovery_edit_save_and_cancel_commit_boundaries_preserve_real_outcomes() {
    use codepursuit_storage::SqliteCommitStage;

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-edit-commit.db");
    let session_id = id("recovery-edit-commit", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let original = rejected_input("commit-original", "commit-command", "original");
    let edit = recovery_edit(&original, "copy");
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER fail_copy BEFORE INSERT ON session_recovery_edits
         BEGIN SELECT RAISE(ABORT, 'injected edit failure'); END;",
    )
    .unwrap();
    assert!(journal.save_recovery_edit(&original, &edit).is_err());
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        None
    );
    assert_eq!(journal.recovery_edit().unwrap(), None);
    raw.execute_batch(
        "DROP TRIGGER fail_copy;
         CREATE TABLE edit_test_parent(id INTEGER PRIMARY KEY);
         CREATE TABLE edit_test_child(id INTEGER REFERENCES edit_test_parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER fail_copy_commit AFTER INSERT ON session_recovery_edits
         BEGIN INSERT INTO edit_test_child(id) VALUES (1); END;",
    ).unwrap();
    assert!(matches!(
        journal.save_recovery_edit(&original, &edit),
        Err(SqliteJournalError::SessionInputDraftOutcomeUnknown {
            operation: "save recovery edit",
            ..
        })
    ));
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        None
    );
    assert_eq!(journal.recovery_edit().unwrap(), None);
    raw.execute_batch("DROP TRIGGER fail_copy_commit;").unwrap();
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("before edit commit");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.save_recovery_edit(&original, &edit)
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        None
    );
    assert_eq!(journal.recovery_edit().unwrap(), None);
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("edit acknowledgement lost");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.save_recovery_edit(&original, &edit)
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        Some(original.clone())
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit.clone()));
    journal.save_recovery_edit(&original, &edit).unwrap();

    raw.execute_batch(
        "CREATE TRIGGER fail_cancel_commit AFTER DELETE ON session_recovery_edits
         BEGIN INSERT INTO edit_test_child(id) VALUES (1); END;",
    )
    .unwrap();
    assert!(matches!(
        journal.cancel_recovery_edit(&original.recovery_id, original.version),
        Err(SqliteJournalError::SessionInputDraftOutcomeUnknown {
            operation: "cancel recovery edit",
            ..
        })
    ));
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit.clone()));
    raw.execute_batch("DROP TRIGGER fail_cancel_commit;")
        .unwrap();
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("before cancel commit");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.cancel_recovery_edit(&original.recovery_id, original.version)
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("cancel acknowledgement lost");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.cancel_recovery_edit(&original.recovery_id, original.version)
        ))
        .is_err()
    );
    drop(journal);
    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.recovery_edit().unwrap(), None);
    assert_eq!(
        reopened.recovered_input(&original.recovery_id).unwrap(),
        Some(original.clone())
    );
    reopened
        .cancel_recovery_edit(&original.recovery_id, original.version)
        .unwrap();
}

#[test]
fn recovery_edit_snapshot_merge_rolls_back_or_commits_as_one_operation() {
    use codepursuit_storage::SqliteCommitStage;

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-edit-merge.db");
    let session_id = id("recovery-edit-merge", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let original = rejected_input("merge-original", "merge-command", "original");
    let edit = recovery_edit(&original, "merged content");
    journal.save_recovery_edit(&original, &edit).unwrap();
    let composer = SessionInputDraft {
        version: 1,
        input: "composer".to_owned(),
        attachments: Vec::new(),
    };
    let mut merged = original.clone();
    merged.version += 1;
    merged.input = edit.input.clone();
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER fail_merge_cleanup BEFORE DELETE ON session_recovery_edits
         BEGIN SELECT RAISE(ABORT, 'injected merge failure'); END;",
    )
    .unwrap();
    assert!(
        journal
            .save_input_snapshot(&composer, &[merged.clone()])
            .is_err()
    );
    assert_eq!(journal.input_draft().unwrap(), None);
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        Some(original.clone())
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit.clone()));
    raw.execute_batch("DROP TRIGGER fail_merge_cleanup;")
        .unwrap();
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("before merge commit");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.save_input_snapshot(&composer, &[merged.clone()])
        ))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(
        journal.recovered_input(&original.recovery_id).unwrap(),
        Some(original)
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("merge acknowledgement lost");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(
            || journal.save_input_snapshot(&composer, &[merged.clone()])
        ))
        .is_err()
    );
    drop(journal);
    let journal = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
    assert_eq!(
        journal.recovered_input(&merged.recovery_id).unwrap(),
        Some(merged)
    );
    assert_eq!(journal.recovery_edit().unwrap(), None);
}

#[test]
fn recovery_edit_open_checks_binding_within_the_same_session() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-edit-binding.db");
    let parent_id = id("binding-parent", SessionId::new);
    let other_id = id("binding-other", SessionId::new);
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    let original = rejected_input("parent-item", "parent-command", "parent");
    parent
        .save_recovery_edit(&original, &recovery_edit(&original, "copy"))
        .unwrap();
    let mut other = SqliteRuntimeJournal::create_in_database(&path, other_id.clone()).unwrap();
    let other_input = rejected_input("other-item", "other-command", "other");
    other
        .save_recovery_edit(&other_input, &recovery_edit(&other_input, "other copy"))
        .unwrap();
    drop(parent);
    drop(other);
    let raw = Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE session_recovery_edits SET recovery_id = ?1 WHERE session_id = ?2",
        params![other_input.recovery_id, parent_id.as_str()],
    )
    .unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::open(&path, parent_id.clone()),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
    assert!(SqliteRuntimeJournal::open(&path, other_id).is_ok());
    raw.execute("UPDATE session_recovery_edits SET recovery_id = ?1, base_version = 2 WHERE session_id = ?2", params![original.recovery_id, parent_id.as_str()]).unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::open(&path, parent_id.clone()),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
    raw.execute("UPDATE session_recovery_edits SET base_version = 1, attachments_json = 'not-json' WHERE session_id = ?1", [parent_id.as_str()]).unwrap();
    assert!(SqliteRuntimeJournal::open(&path, parent_id).is_err());
}

#[test]
fn recovery_edit_only_material_reference_survives_backup_and_reopen() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("recovery-edit-material.db");
    let backup = directory.path().join("recovery-edit-material-backup.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("recovery-edit-material", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let text = "one 选择🙂 two";
    let material = journal
        .create_input_material(&cas_root, "source", text)
        .unwrap();
    let selection = InputAttachmentSelection::material(
        InputAttachmentPath::material("source", 1).unwrap(),
        material.source_blob.clone(),
        text.find('选').unwrap()..text.find(" two").unwrap(),
    )
    .unwrap();
    let original = rejected_input("material-item", "material-command", "original");
    let mut edit = recovery_edit(&original, "edited");
    edit.attachments.push(selection);
    journal.save_recovery_edit(&original, &edit).unwrap();
    assert!(journal.delete_input_material("source").unwrap());
    assert!(
        journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .is_empty()
    );
    backup_database(&database, &backup).unwrap();
    assert_eq!(
        validate_database_backup(&backup, &cas_root).unwrap().blobs,
        1
    );
    let restored = SqliteRuntimeJournal::open(&backup, session_id).unwrap();
    assert_eq!(
        restored.recovered_input(&original.recovery_id).unwrap(),
        Some(original)
    );
    assert_eq!(restored.recovery_edit().unwrap(), Some(edit));
    assert_eq!(
        restored
            .read_cas_blob(&cas_root, &material.source_blob)
            .unwrap(),
        text.as_bytes()
    );
}

#[test]
fn draft_and_recovery_limit_text_by_utf8_bytes_without_reducing_metadata_budget() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("input-text-limit.db");
    let session_id = id("input-text-limit-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    let text = format!("{}é", "a".repeat(64 * 1024 - 2));
    let path = InputAttachmentPath::new(format!("/{}", "m".repeat(255))).unwrap();
    let attachments = vec![InputAttachmentSelection::whole_file(path); 400];
    let draft = SessionInputDraft {
        version: 1,
        input: text.clone(),
        attachments: attachments.clone(),
    };
    let mut recovery = rejected_input("recovery-limit", "recovery-limit-command", &text);
    recovery.attachments = attachments;
    journal
        .save_input_snapshot(&draft, &[recovery.clone()])
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft.clone()));
    assert_eq!(journal.recovered_inputs().unwrap(), vec![recovery.clone()]);

    let too_long = format!("{text}é");
    let invalid_draft = SessionInputDraft {
        version: 2,
        input: too_long.clone(),
        ..draft
    };
    assert!(matches!(
        journal.save_input_snapshot(&invalid_draft, &[recovery.clone()]),
        Err(SqliteJournalError::SessionInputDraftContentTooLarge { maximum: 65536 })
    ));
    recovery.input = too_long;
    assert!(matches!(
        SqliteRuntimeJournal::validate_recovered_input(&recovery),
        Err(SqliteJournalError::RecoveredInputContentTooLarge { maximum: 65536 })
    ));
}

#[test]
fn material_create_lost_ack_is_verified_and_retried_by_same_id_at_capacity() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("material-unknown.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("material-unknown-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    for index in 0..63 {
        journal
            .create_input_material(&cas_root, &format!("entry-{index}"), "shared")
            .unwrap();
    }
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("simulate lost material create acknowledgement");
        }
    });
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        journal.create_input_material(&cas_root, "last", "完整\r\nmaterial")
    }));
    assert!(outcome.is_err());
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let expected = MutationBlobInput::new(
        "完整\r\nmaterial".as_bytes().to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap()
    .reference();
    let material = journal.input_material("last").unwrap().unwrap();
    assert_eq!(material.source_blob, expected);
    assert_eq!(journal.input_materials().unwrap().len(), 64);
    assert_eq!(
        journal
            .create_input_material(&cas_root, "last", "完整\r\nmaterial")
            .unwrap(),
        material
    );
    assert_eq!(journal.input_materials().unwrap().len(), 64);
    assert!(matches!(
        journal.create_input_material(&cas_root, "overflow", "new"),
        Err(SqliteJournalError::InputMaterialCapacity { .. })
    ));
    assert!(matches!(
        journal.create_input_material(&cas_root, "last", "different"),
        Err(SqliteJournalError::InputMaterialConflict { .. })
    ));
}

#[test]
fn material_collection_counts_original_bytes_at_eight_mib_and_allows_idempotent_retry() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("material-byte-capacity.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("material-byte-capacity-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let half = "x".repeat(MAX_INPUT_MATERIAL_BYTES / 2);
    let first = journal
        .create_input_material(&cas_root, "first", &half)
        .unwrap();
    let second = journal
        .create_input_material(&cas_root, "second", &half)
        .unwrap();
    assert_eq!(first.source_blob, second.source_blob);
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let materials = reopened.input_materials().unwrap();
    assert_eq!(materials.len(), 2);
    assert_eq!(
        materials
            .iter()
            .map(|item| item.source_blob.size_bytes())
            .sum::<u64>(),
        MAX_INPUT_MATERIAL_BYTES as u64
    );
    assert_eq!(
        reopened.input_material("second").unwrap(),
        Some(second.clone())
    );
    assert_eq!(
        reopened
            .create_input_material(&cas_root, "second", &half)
            .unwrap(),
        second
    );
    assert!(matches!(
        reopened.create_input_material(&cas_root, "one-more-byte", "x"),
        Err(SqliteJournalError::InputMaterialCapacity {
            maximum_bytes: MAX_INPUT_MATERIAL_BYTES,
            ..
        })
    ));
    assert_eq!(reopened.input_materials().unwrap(), materials);
}

#[test]
fn material_commit_error_is_typed_unknown_and_same_identity_can_be_retried() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("material-commit-error.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("material-commit-error-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let raw = Connection::open(&database).unwrap();
    raw.execute_batch("CREATE TABLE material_test_parent(id INTEGER PRIMARY KEY); CREATE TABLE material_test_child(id INTEGER REFERENCES material_test_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER fail_material_commit AFTER INSERT ON session_input_materials BEGIN INSERT INTO material_test_child(id) VALUES (1); END;").unwrap();
    assert!(
        matches!(journal.create_input_material(&cas_root, "retry", "source"), Err(SqliteJournalError::InputMaterialOutcomeUnknown { material_id, .. }) if material_id == "retry")
    );
    assert!(journal.input_material("retry").unwrap().is_none());
    raw.execute_batch("DROP TRIGGER fail_material_commit; DROP TABLE material_test_child; DROP TABLE material_test_parent;").unwrap();
    let material = journal
        .create_input_material(&cas_root, "retry", "source")
        .unwrap();
    assert_eq!(journal.input_material("retry").unwrap(), Some(material));
}

#[test]
fn recovery_and_backup_reject_persisted_material_ranges_inside_utf8_characters() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("material-invalid-range.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("material-invalid-range-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let text = "A中🙂Z";
    let material = journal
        .create_input_material(&cas_root, "source", text)
        .unwrap();
    let path = InputAttachmentPath::material("source", 1).unwrap();
    let valid =
        InputAttachmentSelection::material(path.clone(), material.source_blob.clone(), 1..8)
            .unwrap();
    valid.validate_material_text(text).unwrap();
    journal
        .save_input_draft("draft".to_owned(), vec![valid])
        .unwrap();
    journal.startup_recovery_report(&cas_root).unwrap();
    validate_database_backup(&database, &cas_root).unwrap();

    for (name, range) in [("start", 2..4), ("end", 1..3)] {
        let invalid =
            InputAttachmentSelection::material(path.clone(), material.source_blob.clone(), range)
                .unwrap();
        assert!(invalid.validate_material_text(text).is_err());
        journal
            .save_input_draft("draft".to_owned(), vec![invalid.clone()])
            .unwrap();
        drop(journal);
        journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
        assert_eq!(
            journal.input_draft().unwrap().unwrap().attachments,
            vec![invalid]
        );
        let recovery_error = journal.startup_recovery_report(&cas_root).unwrap_err();
        assert!(
            matches!(recovery_error, SqliteJournalError::CorruptDatabase { detail } if detail.contains("UTF-8 byte range"))
        );
        let backup = directory.path().join(format!("invalid-{name}-backup.db"));
        backup_database(&database, &backup).unwrap();
        let backup_error = validate_database_backup(&backup, &cas_root).unwrap_err();
        assert!(
            matches!(backup_error, SqliteJournalError::CorruptDatabase { detail } if detail.contains("UTF-8 byte range"))
        );
    }
}

#[test]
fn material_selection_survives_collection_delete_and_backup_until_last_reference_is_removed() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("material-references.db");
    let backup = directory.path().join("material-backup.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("material-references-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let text = "private-before\r\n选择🙂\tprivate-after";
    let material = journal
        .create_input_material(&cas_root, "source", text)
        .unwrap();
    let start = text.find('选').unwrap();
    let end = text.find('\t').unwrap();
    let path = InputAttachmentPath::material("source", 1).unwrap();
    let selection =
        InputAttachmentSelection::material(path.clone(), material.source_blob.clone(), start..end)
            .unwrap();
    selection.validate_material_text(text).unwrap();
    let slice = MutationBlobInput::new(
        text.as_bytes()[start..end].to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let captured = InputAttachment::new(
        path,
        journal.publish_input_attachment(&cas_root, &slice).unwrap(),
    )
    .unwrap();
    let draft = SessionInputDraft {
        version: 1,
        input: "draft".to_owned(),
        attachments: vec![selection.clone()],
    };
    let mut recovered = rejected_input(
        "material-recovery",
        "material-recovery-command",
        "recovered",
    );
    recovered.attachments = vec![selection.clone()];
    recovered.captured_attachments = vec![captured.clone()];
    journal
        .save_input_snapshot(&draft, &[recovered.clone()])
        .unwrap();
    let queued = journal
        .enqueue_follow_up(
            "queued".to_owned(),
            vec![selection.clone()],
            vec![captured.clone()],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    assert!(journal.delete_input_material("source").unwrap());
    assert!(journal.input_materials().unwrap().is_empty());
    assert!(
        journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .is_empty()
    );
    backup_database(&database, &backup).unwrap();
    assert_eq!(
        validate_database_backup(&backup, &cas_root).unwrap().blobs,
        2
    );
    drop(journal);
    let backup_journal = SqliteRuntimeJournal::open(&backup, session_id.clone()).unwrap();
    assert_eq!(backup_journal.input_draft().unwrap(), Some(draft));
    assert_eq!(backup_journal.recovered_inputs().unwrap(), vec![recovered]);
    assert_eq!(
        backup_journal.follow_up_queue().unwrap(),
        vec![queued.clone()]
    );
    assert_eq!(
        backup_journal
            .read_cas_blob(&cas_root, &material.source_blob)
            .unwrap(),
        text.as_bytes()
    );
    drop(backup_journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    journal
        .save_input_snapshot(
            &SessionInputDraft {
                version: 2,
                input: String::new(),
                attachments: Vec::new(),
            },
            &[],
        )
        .unwrap();
    assert!(
        journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .is_empty()
    );
    let recalled = journal.recall_follow_up(&queued.queue_id).unwrap().unwrap();
    assert_eq!(recalled.attachments, vec![selection]);
    assert_eq!(recalled.captured_attachments, vec![captured]);
    let orphaned = journal
        .startup_recovery_report(&cas_root)
        .unwrap()
        .orphan_blobs;
    assert_eq!(orphaned.len(), 2);
    assert!(
        orphaned
            .iter()
            .any(|blob| blob.digest_sha256 == material.source_blob.digest().to_lower_hex())
    );
}

#[test]
fn recovery_snapshot_survives_full_queue_and_versions_edits_independently() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-snapshot.db");
    let session_id = id("recovery-snapshot-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    for n in 0..64 {
        journal
            .enqueue_follow_up(
                format!("queued {n}"),
                Vec::new(),
                Vec::new(),
                FollowUpQueueKind::FollowUp,
            )
            .unwrap();
    }
    let composer = SessionInputDraft {
        version: 9,
        input: "NEW_COMPOSER_MARKER".to_owned(),
        attachments: vec![InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("new.txt").unwrap(),
        )],
    };
    let mut first = rejected_input(
        "old-guidance-1",
        "guidance-1",
        "OLD_UNSAVED_GUIDANCE_MARKER",
    );
    first.attachments.push(InputAttachmentSelection::whole_file(
        InputAttachmentPath::new("old.txt").unwrap(),
    ));
    let second = rejected_input(
        "old-guidance-2",
        "guidance-2",
        "OLD_UNSAVED_GUIDANCE_MARKER",
    );
    journal
        .save_input_snapshot(&composer, &[first.clone(), second.clone()])
        .unwrap();
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(journal.follow_up_queue().unwrap().len(), 64);
    assert_eq!(journal.input_draft().unwrap(), Some(composer.clone()));
    assert_eq!(
        journal.recovered_inputs().unwrap(),
        vec![first.clone(), second.clone()]
    );
    Connection::open(&path).unwrap().execute_batch(
        "CREATE TRIGGER reject_snapshot_row BEFORE INSERT ON recovered_inputs WHEN NEW.recovery_id = 'reject-me' BEGIN SELECT RAISE(ABORT, 'injected snapshot failure'); END;"
    ).unwrap();
    let mut newer_composer = composer.clone();
    newer_composer.version += 1;
    newer_composer.input = "edited composer".to_owned();
    let failure = rejected_input("reject-me", "rejected-insert", "input");
    assert!(
        journal
            .save_input_snapshot(&newer_composer, &[first.clone(), failure])
            .is_err()
    );
    assert_eq!(journal.input_draft().unwrap(), Some(composer.clone()));
    assert_eq!(
        journal.recovered_inputs().unwrap(),
        vec![first.clone(), second.clone()]
    );
    first.version = 2;
    first.input = "edited old guidance".to_owned();
    assert!(journal.update_recovered_input(1, &first).unwrap());
    assert!(
        !journal
            .delete_recovered_input(&first.recovery_id, 1)
            .unwrap()
    );
    assert_eq!(journal.input_draft().unwrap(), Some(composer.clone()));
    assert_eq!(
        journal.recovered_inputs().unwrap(),
        vec![first.clone(), second.clone()]
    );
    assert!(
        journal
            .delete_recovered_input(&first.recovery_id, 2)
            .unwrap()
    );
    assert_eq!(journal.recovered_inputs().unwrap(), vec![second.clone()]);
    let too_many = (0..=MAX_RECOVERED_INPUTS)
        .map(|n| rejected_input(&format!("id-{n}"), &format!("command-{n}"), "text"))
        .collect::<Vec<_>>();
    assert!(matches!(
        journal.save_input_snapshot(&composer, &too_many),
        Err(SqliteJournalError::RecoveredInputCapacity { .. })
    ));
    assert_eq!(journal.recovered_inputs().unwrap(), vec![second]);
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
}

#[test]
fn recovery_acceptance_and_ack_loss_resolve_by_command_and_turn() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovery-atomic.db");
    let session_id = id("recovery-atomic-session", SessionId::new);
    let turn_id = id("recovery-atomic-turn", TurnId::new);
    let command_id = id("recovery-atomic-command", CommandId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let composer = SessionInputDraft {
        version: 3,
        input: "new composer".to_owned(),
        attachments: Vec::new(),
    };
    let first = rejected_input("old-1", "old-cmd-1", "same old text");
    let second = rejected_input("old-2", "old-cmd-2", "same old text");
    journal
        .save_input_snapshot(&composer, &[first.clone(), second.clone()])
        .unwrap();
    let edit = recovery_edit(&first, "unsubmitted edit");
    journal.save_recovery_edit(&first, &edit).unwrap();
    let source = InputConsumption::Recovery {
        recovery_id: first.recovery_id.clone(),
        version: first.version,
    };
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &first.input);
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::BeforeCommit {
            panic!("before commit")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| journal.commit_start_turn(
            command_id.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&source)
        )))
        .is_err()
    );
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert!(
        !journal
            .user_input_accepted(&command_id, &turn_id, None)
            .unwrap()
    );
    assert_eq!(
        journal.recovered_inputs().unwrap(),
        vec![first.clone(), second.clone()]
    );
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &first.input);
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("ack lost")
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| journal.commit_start_turn(
            command_id.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&source)
        )))
        .is_err()
    );
    drop(journal);
    let journal = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(
        journal
            .user_input_accepted(&command_id, &turn_id, None)
            .unwrap()
    );
    assert!(
        !journal
            .user_input_accepted(&command_id, &id("different-turn", TurnId::new), None)
            .unwrap()
    );
    assert!(
        !journal
            .user_input_accepted(&command_id, &turn_id, Some("unrelated-queue"))
            .unwrap()
    );
    assert!(
        !journal
            .user_input_accepted(&id("different-command", CommandId::new), &turn_id, None)
            .unwrap()
    );
    assert_eq!(journal.recovered_inputs().unwrap(), vec![second]);
    assert_eq!(journal.recovery_edit().unwrap(), None);
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
}

#[test]
fn accepting_a_newer_composer_version_retires_an_older_saved_snapshot() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("composer-superseded.db");
    let session_id = id("composer-superseded-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let saved = SessionInputDraft {
        version: 5,
        input: "older saved draft A".to_owned(),
        attachments: vec![InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("old.txt").unwrap(),
        )],
    };
    journal.save_input_snapshot(&saved, &[]).unwrap();

    // The user edits A into B without saving that intermediate composer.
    let turn_id = id("composer-edited-turn", TurnId::new);
    let command_id = id("composer-edited-command", CommandId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, "edited input B");
    journal
        .commit_start_turn(
            command_id.clone(),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Composer { version: 6 }),
        )
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), None);
    assert_eq!(journal.input_draft_version().unwrap(), 6);
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert!(
        reopened
            .user_input_accepted(&command_id, &turn_id, None)
            .unwrap()
    );
    assert_eq!(reopened.input_draft().unwrap(), None);
    assert_eq!(reopened.input_draft_version().unwrap(), 6);
    let submitted = SessionInputDraft {
        version: 6,
        input: "edited input B".to_owned(),
        attachments: Vec::new(),
    };
    assert!(matches!(
        reopened.save_input_snapshot(&submitted, &[]),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    assert!(matches!(
        reopened.save_input_snapshot(&saved, &[]),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
}

#[test]
fn old_acceptance_preserves_new_composer_and_consumed_version_cannot_be_resaved() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("composer-version.db");
    let session_id = id("composer-version-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let new = SessionInputDraft {
        version: 7,
        input: "NEW_COMPOSER_MARKER".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_input_snapshot(&new, &[]).unwrap();
    let turn_id = id("old-submission-turn", TurnId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, "OLD_SUBMISSION");
    journal
        .commit_start_turn(
            id("old-submission-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Composer { version: 6 }),
        )
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(new.clone()));
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.input_draft_version().unwrap(), 7);
    assert_eq!(reopened.input_draft().unwrap(), Some(new));

    let path = directory.path().join("composer-consumed.db");
    let mut journal =
        SqliteRuntimeJournal::create(&path, id("composer-consumed-session", SessionId::new))
            .unwrap();
    let submitted = SessionInputDraft {
        version: 7,
        input: "submitted".to_owned(),
        attachments: Vec::new(),
    };
    journal.save_input_snapshot(&submitted, &[]).unwrap();
    let turn_id = id("consumed-turn", TurnId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &submitted.input);
    journal
        .commit_start_turn(
            id("consumed-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
            Some(&InputConsumption::Composer { version: 7 }),
        )
        .unwrap();
    assert_eq!(journal.input_draft().unwrap(), None);
    assert_eq!(journal.input_draft_version().unwrap(), 7);
    assert!(matches!(
        journal.save_input_snapshot(&submitted, &[]),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
}

#[test]
fn enqueue_transfers_only_its_recovery_source_after_capacity_check() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("enqueue-source.db");
    let session_id = id("enqueue-source-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let composer = SessionInputDraft {
        version: 1,
        input: "new".to_owned(),
        attachments: Vec::new(),
    };
    let recovered = rejected_input("to-queue", "queue-original-command", "retry me");
    journal
        .save_input_snapshot(&composer, std::slice::from_ref(&recovered))
        .unwrap();
    let edit = recovery_edit(&recovered, "queue edit");
    journal.save_recovery_edit(&recovered, &edit).unwrap();
    for n in 0..64 {
        journal
            .enqueue_follow_up(
                format!("queued {n}"),
                Vec::new(),
                Vec::new(),
                FollowUpQueueKind::FollowUp,
            )
            .unwrap();
    }
    let queue_id = SqliteRuntimeJournal::new_follow_up_queue_id();
    let source = InputConsumption::Recovery {
        recovery_id: recovered.recovery_id.clone(),
        version: recovered.version,
    };
    assert!(matches!(
        journal.enqueue_follow_up_with_id(
            queue_id.clone(),
            recovered.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&source)
        ),
        Err(SqliteJournalError::FollowUpQueueFull { .. })
    ));
    assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered.clone()]);
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit.clone()));
    assert!(journal.follow_up_queue_entry(&queue_id).unwrap().is_none());
    journal.clear_follow_up_queue().unwrap();
    let stale = InputConsumption::Recovery {
        recovery_id: recovered.recovery_id.clone(),
        version: recovered.version + 1,
    };
    assert!(matches!(
        journal.enqueue_follow_up_with_id(
            queue_id.clone(),
            recovered.input.clone(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&stale)
        ),
        Err(SqliteJournalError::InputVersionConflict { .. })
    ));
    assert!(journal.follow_up_queue_entry(&queue_id).unwrap().is_none());
    assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered.clone()]);
    assert_eq!(journal.recovery_edit().unwrap(), Some(edit));
    journal
        .enqueue_follow_up_with_id(
            queue_id.clone(),
            recovered.input,
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
            Some(&source),
        )
        .unwrap();
    drop(journal);
    let journal = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(
        journal
            .follow_up_queue_entry(&queue_id)
            .unwrap()
            .unwrap()
            .input,
        "retry me"
    );
    assert!(journal.recovered_inputs().unwrap().is_empty());
    assert_eq!(journal.recovery_edit().unwrap(), None);
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
}

#[test]
fn stale_recovery_version_rolls_back_the_acceptance_transaction() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("stale-recovery.db");
    let session_id = id("stale-recovery-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let composer = SessionInputDraft {
        version: 1,
        input: "new".to_owned(),
        attachments: Vec::new(),
    };
    let recovered = rejected_input("stale-entry", "stale-original", "old");
    journal
        .save_input_snapshot(&composer, std::slice::from_ref(&recovered))
        .unwrap();
    let turn_id = id("stale-recovery-turn", TurnId::new);
    let command_id = id("stale-recovery-command", CommandId::new);
    for source in [
        InputConsumption::Recovery {
            recovery_id: recovered.recovery_id.clone(),
            version: 0,
        },
        InputConsumption::Recovery {
            recovery_id: "missing".to_owned(),
            version: 1,
        },
    ] {
        let (reduction, ledger) = start_turn(journal.projection(), &turn_id, &recovered.input);
        assert!(matches!(
            journal.commit_start_turn(
                command_id.clone(),
                Revision(0),
                reduction,
                ledger,
                Some(&source)
            ),
            Err(SqliteJournalError::InputVersionConflict { .. })
        ));
        assert_eq!(journal.projection().revision(), Revision(0));
        assert!(
            !journal
                .user_input_accepted(&command_id, &turn_id, None)
                .unwrap()
        );
        assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered.clone()]);
    }
    drop(journal);
    let journal = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(journal.projection().revision(), Revision(0));
    assert_eq!(journal.input_draft().unwrap(), Some(composer));
    assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered]);
}

#[test]
fn unknown_recovered_attachment_is_owned_for_recovery_backup_and_delete() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("recovered-cas.db");
    let cas_root = directory.path().join("recovered-cas.db.cas");
    let session_id = id("recovered-cas-session", SessionId::new);
    let blob = MutationBlobInput::new(
        b"captured before unknown enqueue".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let selection =
        InputAttachmentSelection::whole_file(InputAttachmentPath::new("notes.txt").unwrap());
    let captured =
        InputAttachment::new(selection.path().clone(), blob.reference().clone()).unwrap();
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal.publish_input_attachment(&cas_root, &blob).unwrap();
    let mut recovered = rejected_input("unknown-enqueue", "unused-command", "unknown send");
    recovered.state = RecoveredInputState::Unknown;
    recovered.attempt = InputAttempt::Enqueue {
        queue_id: "queue-unknown".to_owned(),
    };
    recovered.attachments = vec![selection];
    recovered.captured_attachments = vec![captured.clone()];
    let composer = SessionInputDraft {
        version: 1,
        input: "new composer".to_owned(),
        attachments: Vec::new(),
    };
    journal
        .save_input_snapshot(&composer, &[recovered.clone()])
        .unwrap();
    assert!(
        journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .is_empty()
    );
    drop(journal);
    assert_eq!(validate_database_backup(&path, &cas_root).unwrap().blobs, 1);
    let journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered]);
    assert_eq!(
        journal.read_cas_blob(&cas_root, captured.blob()).unwrap(),
        b"captured before unknown enqueue"
    );
    drop(journal);
    let scope = SqliteRuntimeJournal::delete_scope(&path, &session_id).unwrap();
    assert_eq!(scope.reclaimable_blobs.len(), 1);
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &path,
        &session_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    assert_eq!(pending.deleted_sessions, vec![session_id]);
    assert_eq!(pending.cas_candidates.len(), 1);
}

#[test]
fn local_review_start_and_outcome_reopen_without_parent_provider_history() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("local-review.db");
    let session_id = id("local-review-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let turn_id = id("local-review-turn", TurnId::new);
    let started = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "commit 1111111111111111111111111111111111111111 (first parent 2222222222222222222222222222222222222222)".to_owned(),
        task: "review changed files".to_owned(),
        scope: "commit".to_owned(),
        resolved_base: Some("2222222222222222222222222222222222222222".to_owned()),
        resolved_head: Some("1111111111111111111111111111111111111111".to_owned()),
        branch: None,
        selected_paths: vec!["src/lib.rs".to_owned()],
        child_session_id: id("research-local-review-child", SessionId::new),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let mut legacy_json = serde_json::to_value(&started).unwrap();
    legacy_json.as_object_mut().unwrap().remove("resolved_head");
    let legacy: ReviewStartedPayload = serde_json::from_value(legacy_json.clone()).unwrap();
    assert_eq!(legacy.resolved_head, None);
    assert_eq!(legacy.branch, None);
    assert_eq!(serde_json::to_value(legacy).unwrap(), legacy_json);
    for (mode, wire) in [
        (codepursuit_protocol::ReviewComparisonMode::Exact, "exact"),
        (
            codepursuit_protocol::ReviewComparisonMode::MergeBase,
            "merge_base",
        ),
    ] {
        let mut branch_review = started.clone();
        branch_review.branch = Some(codepursuit_protocol::ReviewBranchTarget {
            base_ref: "main".to_owned(),
            head_ref: "topic".to_owned(),
            comparison: mode,
            base_ref_commit: "base-tip".to_owned(),
        });
        let mut wire_value = serde_json::to_value(&branch_review).unwrap();
        assert_eq!(wire_value["branch"]["comparison"], wire);
        assert_eq!(
            serde_json::from_value::<ReviewStartedPayload>(wire_value.clone()).unwrap(),
            branch_review
        );
        wire_value.as_object_mut().unwrap().remove("branch");
        let previous: ReviewStartedPayload = serde_json::from_value(wire_value.clone()).unwrap();
        assert_eq!(previous.branch, None);
        assert_eq!(serde_json::to_value(previous).unwrap(), wire_value);
    }
    journal
        .commit_review_started(
            id("local-review-start-command", CommandId::new),
            Revision(0),
            started.clone(),
        )
        .unwrap();
    assert!(journal.projection().current_turn().unwrap().is_review());
    assert!(journal.projection().current_attempt().is_none());
    assert!(
        journal
            .records()
            .first()
            .unwrap()
            .events()
            .first()
            .unwrap()
            .durable_event_envelope()
            .is_some_and(|envelope| matches!(
                envelope.event,
                codepursuit_protocol::DurableEvent::ReviewStarted(_)
            ))
    );

    let result = codepursuit_protocol::ToolResult::json(
        r#"{"schema_version":1,"summary":"found issue","model_requests":1,"usage":[]}"#,
        codepursuit_protocol::ToolResultSensitivity::Workspace,
        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap();
    journal
        .commit_review_outcome(
            id("local-review-outcome-command", CommandId::new),
            Revision(1),
            ReviewOutcomeCommittedPayload {
                turn_id: turn_id.clone(),
                outcome: EffectOutcome::Applied,
                result: Some(result),
            },
        )
        .unwrap();
    assert_eq!(
        journal.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    let turn = reopened.projection().current_turn().unwrap();
    assert!(turn.is_review());
    assert!(turn.attempts().is_empty());
    assert_eq!(turn.review().unwrap().started(), &started);
    assert_eq!(
        turn.review().unwrap().outcome().unwrap().outcome,
        EffectOutcome::Applied
    );
    assert!(
        reopened
            .ledger()
            .iter()
            .any(|entry| matches!(entry, SemanticLedgerEntry::ReviewStarted { .. }))
    );
    assert!(
        reopened
            .ledger()
            .iter()
            .any(|entry| matches!(entry, SemanticLedgerEntry::ReviewOutcomeCommitted { .. }))
    );
}

#[test]
fn local_shell_started_only_reopens_pending_then_unknown_settlement_requires_recovery() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("local-shell-started-only.db");
    let session_id = id("local-shell-started-only-session", SessionId::new);
    let turn_id = id("local-shell-started-only-turn", TurnId::new);
    let started = LocalShellStartedPayload {
        turn_id: turn_id.clone(),
        command: "printf durable shell command".to_owned(),
        scope: LocalShellScope::Workspace,
    };
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal
        .save_input_draft(format!("! {}", started.command), Vec::new())
        .unwrap();
    journal
        .commit_local_shell_started_with_consumption(
            id("local-shell-start-command", CommandId::new),
            Revision(0),
            started.clone(),
            Some(&InputConsumption::Composer { version: 1 }),
        )
        .unwrap();
    assert_eq!(
        journal.input_draft().unwrap(),
        None,
        "the shell start must consume the accepted draft before any process can run"
    );
    assert_eq!(journal.projection().current_attempt(), None);
    assert_eq!(
        journal
            .projection()
            .current_turn()
            .unwrap()
            .local_shell()
            .unwrap()
            .started(),
        &started
    );
    assert!(
        journal
            .projection()
            .current_turn()
            .unwrap()
            .local_shell()
            .unwrap()
            .outcome()
            .is_none()
    );
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    assert_eq!(reopened.input_draft().unwrap(), None);
    let turn = reopened.projection().current_turn().unwrap();
    assert!(turn.attempts().is_empty());
    assert_eq!(turn.local_shell().unwrap().started(), &started);
    assert!(turn.local_shell().unwrap().outcome().is_none());

    let referenced_result = codepursuit_protocol::ToolResult::json(
        r#"{"exit_code":0}"#,
        codepursuit_protocol::ToolResultSensitivity::Workspace,
        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_output_references(vec![ToolOutputReference {
        stream: ToolOutputStream::Stdout,
        digest: "a".repeat(64),
        stored_bytes: 2,
        head_bytes: 2,
        unavailable_bytes: 0,
    }])
    .unwrap();
    assert!(matches!(
        reopened.commit_local_shell_outcome(
            id("local-shell-referenced-result-command", CommandId::new),
            Revision(1),
            LocalShellOutcomeCommittedPayload {
                turn_id: turn_id.clone(),
                outcome: EffectOutcome::Applied,
                result: Some(referenced_result),
            },
        ),
        Err(SqliteJournalError::LocalShellResultHasReferences)
    ));
    assert_eq!(reopened.projection().revision(), Revision(1));
    let mcp_reference = codepursuit_protocol::McpResultReference {
        digest: "b".repeat(64),
        size_bytes: 65_537,
        source: codepursuit_protocol::McpResultMetadata {
            server_id: "fixture".to_owned(),
            tool_name: "read".to_owned(),
            resources: vec!["https://fixture.test/mcp".to_owned()],
            egress_destinations: vec!["fixture.test".to_owned()],
            representation: codepursuit_protocol::McpResultRepresentation::Utf8Text,
        },
    };
    let mcp_result = codepursuit_protocol::ToolResult::text(
        "preview",
        codepursuit_protocol::ToolResultSensitivity::Sensitive,
        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_mcp_result(Some(mcp_reference))
    .unwrap();
    assert!(matches!(
        reopened.commit_local_shell_outcome(
            id("local-shell-mcp-result-command", CommandId::new),
            Revision(1),
            LocalShellOutcomeCommittedPayload {
                turn_id: turn_id.clone(),
                outcome: EffectOutcome::Applied,
                result: Some(mcp_result),
            },
        ),
        Err(SqliteJournalError::LocalShellResultHasReferences)
    ));
    assert_eq!(reopened.projection().revision(), Revision(1));
    assert!(
        reopened
            .projection()
            .current_turn()
            .unwrap()
            .local_shell()
            .unwrap()
            .outcome()
            .is_none()
    );

    reopened
        .commit_local_shell_outcome(
            id("local-shell-unknown-command", CommandId::new),
            reopened.projection().revision(),
            LocalShellOutcomeCommittedPayload {
                turn_id: turn_id.clone(),
                outcome: EffectOutcome::OutcomeUnknown,
                result: None,
            },
        )
        .unwrap();
    let transaction = reopened.records().last().unwrap();
    assert!(matches!(
        transaction
            .events()
            .iter()
            .map(|event| event.event())
            .collect::<Vec<_>>()[..],
        [
            ReducerEvent::LocalShellOutcomeCommitted { .. },
            ReducerEvent::RecoveryRequired
        ]
    ));
    let current = reopened.projection().current_turn().unwrap();
    assert_eq!(
        current.terminal(),
        Some(TurnTerminalState::RecoveryRequired)
    );
    assert_eq!(
        current.local_shell().unwrap().outcome().unwrap().outcome,
        EffectOutcome::OutcomeUnknown
    );
    drop(reopened);

    let recovered = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(
        recovered.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::RecoveryRequired)
    );
    assert!(recovered.projection().current_attempt().is_none());
}

#[test]
fn local_shell_outcome_survives_acknowledgement_loss_without_reexecution() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("local-shell-ack-loss.db");
    let session_id = id("local-shell-ack-loss-session", SessionId::new);
    let turn_id = id("local-shell-ack-loss-turn", TurnId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal
        .commit_local_shell_started(
            id("local-shell-ack-start-command", CommandId::new),
            Revision(0),
            LocalShellStartedPayload {
                turn_id: turn_id.clone(),
                command: "printf committed shell result".to_owned(),
                scope: LocalShellScope::Host,
            },
        )
        .unwrap();
    let outcome = LocalShellOutcomeCommittedPayload {
        turn_id,
        outcome: EffectOutcome::Applied,
        result: Some(
            codepursuit_protocol::ToolResult::json(
                r#"{"termination":"exited","exit_code":0,"stdout":"retained output","stderr":"","omitted_bytes":0}"#,
                codepursuit_protocol::ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap(),
        ),
    };
    journal.set_commit_observer(|stage| {
        if stage == codepursuit_storage::SqliteCommitStage::AfterCommitBeforeAcknowledge {
            panic!("simulated local shell outcome acknowledgement loss");
        }
    });
    let lost_ack = catch_unwind(AssertUnwindSafe(|| {
        journal.commit_local_shell_outcome(
            id("local-shell-ack-outcome-command", CommandId::new),
            Revision(1),
            outcome.clone(),
        )
    }));
    assert!(lost_ack.is_err());
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    let turn = reopened.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    assert!(turn.attempts().is_empty());
    assert_eq!(turn.local_shell().unwrap().outcome(), Some(&outcome));
    assert!(matches!(
        reopened.records().last().unwrap().events()[0].event(),
        ReducerEvent::LocalShellOutcomeCommitted { shell } if shell == &outcome
    ));
}

#[test]
fn model_and_response_language_settings_reopen_with_history_and_selection() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("model-settings.db");
    let session_id = id("model-settings-session", SessionId::new);
    let original = session_descriptor()
        .with_service_tier(Some(ProviderServiceTier::new("priority").unwrap()))
        .with_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap()))
        .with_response_language(Some("zh".to_owned()));
    let model = ProviderModelIdentity::new("updated-model").unwrap();
    let expected = SessionDescriptor::new(
        original.provider_target().with_model(model.clone()),
        original.configuration_snapshot().to_owned(),
    )
    .unwrap()
    .with_reasoning_effort(Some("high".to_owned()))
    .with_service_tier(Some(ProviderServiceTier::new("priority").unwrap()))
    .with_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap()))
    .with_anthropic_thinking(Some(
        AnthropicThinkingSelection::new("enabled", Some(4096)).unwrap(),
    ))
    .with_gemini_thinking(Some(
        GeminiThinkingSelection::level("future_level").unwrap(),
    ))
    .with_response_language(Some("zh".to_owned()));

    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&original).unwrap();
    commit_action(
        &mut journal,
        "model-settings-history",
        ReducerAction::StartTurn {
            turn_id: id("model-settings-turn", TurnId::new),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: id("model-settings-turn", TurnId::new),
            source: codepursuit_core::TurnInputSource::User,
            input: "history survives model selection".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let projection = journal.projection().clone();
    let records = journal.records().to_vec();
    let ledger = journal.ledger().to_vec();
    let counts = journal.durable_counts().unwrap();

    journal
        .update_model_settings_with_observation(
            model,
            Some("high".to_owned()),
            Some(AnthropicThinkingSelection::new("enabled", Some(4096)).unwrap()),
            Some(GeminiThinkingSelection::level("future_level").unwrap()),
            None,
            false,
        )
        .unwrap();
    assert_eq!(journal.session_descriptor(), Some(&expected));
    assert_eq!(journal.projection(), &projection);
    assert_eq!(journal.records(), records);
    assert_eq!(journal.ledger(), ledger);
    assert_eq!(journal.durable_counts().unwrap(), counts);
    journal
        .update_response_language(Some("ja".to_owned()))
        .unwrap();
    let expected = expected.with_response_language(Some("ja".to_owned()));
    assert_eq!(journal.session_descriptor(), Some(&expected));
    assert_eq!(journal.projection(), &projection);
    assert_eq!(journal.records(), records);
    assert_eq!(journal.ledger(), ledger);
    assert_eq!(journal.durable_counts().unwrap(), counts);
    assert_eq!(
        SqliteRuntimeJournal::read_session_descriptor(&path, session_id.clone()).unwrap(),
        expected
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.session_descriptor(), Some(&expected));
    assert_eq!(
        SqliteRuntimeJournal::read_session_descriptor(
            &path,
            id("model-settings-session", SessionId::new)
        )
        .unwrap(),
        expected
    );
    assert_eq!(reopened.projection(), &projection);
    assert_eq!(reopened.records(), records);
    assert_eq!(reopened.ledger(), ledger);
    assert_eq!(reopened.durable_counts().unwrap(), counts);
}

#[test]
fn mcp_snapshot_update_is_expected_descriptor_cas_and_preserves_session_history_and_selections() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("mcp-snapshot.db");
    let session_id = id("mcp-snapshot-session", SessionId::new);
    let original = SessionDescriptor::new(
        session_descriptor().provider_target().clone(),
        r#"{"builtin_policy":"coding","mcp_protocol":"2026-07-28","mcp_servers":[{"id":"old"}],"instruction_policy":"agents"}"#,
    )
    .unwrap()
    .with_collaboration_mode(codepursuit_storage::SessionCollaborationMode::Plan)
    .with_reasoning_effort(Some("native-high".to_owned()))
    .with_service_tier(Some(ProviderServiceTier::new("fast").unwrap()))
    .with_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap()))
    .with_response_language(Some("zh".to_owned()));
    let replacement = r#"{"builtin_policy":"coding","mcp_protocol":"2026-07-28","mcp_servers":[{"id":"new"}],"instruction_policy":"agents"}"#;
    let expected = original.with_configuration_snapshot(replacement).unwrap();

    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&original).unwrap();
    let turn_id = id("mcp-snapshot-turn", TurnId::new);
    commit_action(
        &mut journal,
        "mcp-snapshot-history",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: codepursuit_core::TurnInputSource::User,
            input: "history and effects stay intact".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let projection = journal.projection().clone();
    let records = journal.records().to_vec();
    let ledger = journal.ledger().to_vec();
    let counts = journal.durable_counts().unwrap();

    journal
        .update_mcp_configuration_snapshot(&original, replacement)
        .unwrap();
    assert_eq!(journal.session_descriptor(), Some(&expected));
    assert_eq!(journal.projection(), &projection);
    assert_eq!(journal.records(), records);
    assert_eq!(journal.ledger(), ledger);
    assert_eq!(journal.durable_counts().unwrap(), counts);
    assert!(matches!(
        journal.update_mcp_configuration_snapshot(&original, replacement),
        Err(SqliteJournalError::SessionDescriptorConflict)
    ));
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.session_descriptor(), Some(&expected));
    assert_eq!(reopened.projection(), &projection);
    assert_eq!(reopened.records(), records);
    assert_eq!(reopened.ledger(), ledger);
    assert_eq!(reopened.durable_counts().unwrap(), counts);
}

#[test]
fn model_limit_observations_follow_same_and_new_model_selection() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("model-limit-settings.db");
    let session_id = id("model-limit-session", SessionId::new);
    let original = session_descriptor().with_model_limits(Some(
        ModelContextLimits::new(
            Some(100_000),
            None,
            None,
            ContextLimitSource::DirectoryObservation,
        )
        .unwrap(),
    ));
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&original).unwrap();

    journal
        .update_model_settings_with_observation(
            original.provider_target().model().clone(),
            Some("high".to_owned()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    assert_eq!(
        journal.session_descriptor().unwrap().model_limits(),
        original.model_limits()
    );

    let replacement = ModelContextLimits::new(
        Some(200_000),
        Some(180_000),
        Some(20_000),
        ContextLimitSource::DirectoryObservation,
    )
    .unwrap();
    journal
        .update_model_settings_with_observation(
            original.provider_target().model().clone(),
            Some("high".to_owned()),
            None,
            None,
            Some(replacement.clone()),
            true,
        )
        .unwrap();
    assert_eq!(
        journal.session_descriptor().unwrap().model_limits(),
        Some(&replacement)
    );

    journal
        .update_model_settings_with_observation(
            original.provider_target().model().clone(),
            Some("high".to_owned()),
            None,
            None,
            None,
            true,
        )
        .unwrap();
    assert_eq!(journal.session_descriptor().unwrap().model_limits(), None);

    journal
        .update_model_settings_with_observation(
            ProviderModelIdentity::new("new-model").unwrap(),
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap();
    assert_eq!(journal.session_descriptor().unwrap().model_limits(), None);

    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.session_descriptor().unwrap().model_limits(), None);
}

#[test]
fn descriptor_binding_match_ignores_model_and_reasoning_effort_only() {
    let base = session_descriptor();
    let changed_model = SessionDescriptor::new(
        base.provider_target()
            .with_model(ProviderModelIdentity::new("other-model").unwrap()),
        base.configuration_snapshot().to_owned(),
    )
    .unwrap();
    assert!(base.matches_binding(&changed_model));

    let changed_effort = base.clone().with_reasoning_effort(Some("max".to_owned()));
    assert!(base.matches_binding(&changed_effort));

    let changed_endpoint = SessionDescriptor::new(
        ProviderTargetV1::new(
            base.provider_target().provider_kind().clone(),
            ProviderEndpointV1::new("https://other.invalid", "/v1", "fixture-destination").unwrap(),
            base.provider_target().account_profile().clone(),
            base.provider_target().api_surface().clone(),
            base.provider_target().model().clone(),
            base.provider_target()
                .transport_options_fingerprint()
                .clone(),
        ),
        base.configuration_snapshot().to_owned(),
    )
    .unwrap();
    assert!(!base.matches_binding(&changed_endpoint));

    let changed_configuration =
        SessionDescriptor::new(base.provider_target().clone(), "{\"temperature\":1}").unwrap();
    assert!(!base.matches_binding(&changed_configuration));
}

#[derive(Debug, Default)]
struct RecoveryHookPlanner {
    after_batch_calls: usize,
}

impl ToolPlanner for RecoveryHookPlanner {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        ToolIntent::new(
            call.tool_call_id().clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                "fixture",
                id("fixture-workspace", WorkspaceId::new),
            )
            .unwrap(),
            call.name(),
            call.arguments(),
            vec!["workspace:fixture".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                id("fixture-edit-effect", EffectId::new),
                EffectRecovery::ManualRecovery,
            )],
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    fn after_tool_batch(
        &mut self,
        _session_id: &SessionId,
        _turn_id: &TurnId,
        attempt: &ModelAttemptState,
    ) -> Result<Vec<ToolIntent>, RuntimePortError> {
        self.after_batch_calls += 1;
        if !attempt.tool_calls().iter().any(|call| {
            call.effects().iter().any(|effect| {
                effect.phase() == ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
            })
        }) {
            return Ok(Vec::new());
        }
        Ok(vec![
            ToolIntent::new(
                id("recovery-hook-call", ToolCallId::new),
                ToolPrincipal::new(
                    ToolPrincipalKind::Hook,
                    "fixture-check",
                    id("fixture-workspace", WorkspaceId::new),
                )
                .unwrap(),
                "hook.fixture_check.v1",
                r#"{"schema_version":1,"event":"after_edit"}"#,
                vec!["workspace:read-only".to_owned()],
                Vec::new(),
                vec![PlannedEffect::new(
                    id("recovery-hook-effect", EffectId::new),
                    EffectRecovery::ManualRecovery,
                )],
            )
            .map_err(|error| RuntimePortError::new(error.to_string()))?,
        ])
    }
}

fn start_turn(
    state: &SessionState,
    turn_id: &TurnId,
    input: &str,
) -> (codepursuit_core::Reduction, Vec<SemanticLedgerEntry>) {
    let reduction = reduce(
        state,
        ReducerCommand {
            expected_revision: state.revision(),
            action: ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        },
    )
    .unwrap();
    let ledger = vec![SemanticLedgerEntry::UserInputAccepted {
        turn_id: turn_id.clone(),
        source: codepursuit_core::TurnInputSource::User,
        input: input.to_owned(),
        attachments: Vec::new(),
    }];
    (reduction, ledger)
}

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                id(command, CommandId::new),
                expected_revision,
                reduction,
                ledger,
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

fn prepare_backup_test_mutation(
    journal: &mut SqliteRuntimeJournal,
    turn_id: &TurnId,
    workspace: &WorkspaceRootBindingV1,
    cas_root: &std::path::Path,
    label: &str,
    operation: ManagedMutationOperation,
    start_tool_effect: bool,
) -> WorkspaceMutationId {
    let session_id = journal.projection().session_id().clone();
    let attempt_id = id(&format!("{label}-attempt"), ModelAttemptId::new);
    let tool_call_id = id(&format!("{label}-call"), ToolCallId::new);
    let effect_id = id(&format!("{label}-effect"), EffectId::new);
    let mutation_id = id(&format!("{label}-mutation"), WorkspaceMutationId::new);
    let proposed = MutationBlobInput::new(
        b"new file body".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let existing = MutationBlobInput::new(
        b"previous file body".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let expected_base = if operation == ManagedMutationOperation::Create {
        ExpectedWorkspaceBaseV1::Absent
    } else {
        ExpectedWorkspaceBaseV1::Existing {
            identity: PlatformFileIdentityV1::new(b"backup-test-file-identity".to_vec()).unwrap(),
            content: existing.reference(),
        }
    };
    let backup = (operation != ManagedMutationOperation::Create).then_some(existing);
    let binding = |digest| {
        ToolIntentBindingV1::new(
            session_id.clone(),
            turn_id.clone(),
            attempt_id.clone(),
            tool_call_id.clone(),
            digest,
            effect_id.clone(),
        )
    };
    let request_for = |digest| {
        PrepareMutationRequest::new(
            mutation_id.clone(),
            workspace.workspace_id().clone(),
            WorkspaceRelativePathV1::new("backup-test.txt").unwrap(),
            operation,
            expected_base.clone(),
            Some(proposed.clone()),
            backup.clone(),
            binding(digest),
        )
        .unwrap()
    };

    commit_action(
        journal,
        &format!("{label}-start-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    let provisional = request_for(codepursuit_core::IntentDigest::new("provisional").unwrap());
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "managed-write",
            workspace.workspace_id().clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec!["workspace:backup-test.txt".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = request_for(intent.digest().clone());
    let proposal = ToolProposal::new(
        tool_call_id.clone(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        intent.normalized_arguments(),
    )
    .unwrap();
    commit_action(
        journal,
        &format!("{label}-proposal"),
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{label}-intent"),
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal,
            intent: intent.clone(),
        }],
    );
    commit_action(
        journal,
        &format!("{label}-authorization"),
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    let approval_id = id(&format!("{label}-approval"), ApprovalId::new);
    commit_action(
        journal,
        &format!("{label}-approval-request"),
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{label}-approval-resolve"),
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
        vec![SemanticLedgerEntry::ApprovalResolved {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id,
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        }],
    );
    commit_action(
        journal,
        &format!("{label}-effect"),
        ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            effect_id: effect_id.clone(),
        },
        Vec::new(),
    );
    journal.bind_cas_root(cas_root).unwrap();
    journal
        .prepare_managed_mutation(
            cas_root,
            id(&format!("{label}-prepare"), CommandId::new),
            journal.projection().revision(),
            &request,
        )
        .unwrap();
    if start_tool_effect {
        commit_action(
            journal,
            &format!("{label}-start-effect"),
            ReducerAction::StartToolEffect {
                attempt_id,
                tool_call_id,
                intent_digest: intent.digest().clone(),
                effect_id,
            },
            Vec::new(),
        );
    }
    mutation_id
}

fn create_public_private_fixture(path: &std::path::Path, session_id: &SessionId) {
    let turn_id = id("public-private-turn", TurnId::new);
    let attempt_id = id("public-private-attempt", ModelAttemptId::new);
    let mut journal = SqliteRuntimeJournal::create(path, session_id.clone()).unwrap();
    commit_action(
        &mut journal,
        "public-private-turn-command",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: codepursuit_core::TurnInputSource::User,
            input: "public/private".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        &mut journal,
        "public-private-attempt-command",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        &mut journal,
        "public-private-transport-command",
        ReducerAction::RecordProviderTransportEnded { attempt_id },
        Vec::new(),
    );
}

#[test]
fn checkpoint_reopens_and_fork_shares_only_the_immutable_ledger_prefix() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("checkpoint.db");
    let parent_id = id("checkpoint-parent", SessionId::new);
    let child_id = id("checkpoint-child", SessionId::new);
    let turn_id = id("checkpoint-turn", TurnId::new);
    let attempt_id = id("checkpoint-attempt", ModelAttemptId::new);
    let assistant_id = id("checkpoint-assistant", AssistantItemId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("checkpoint-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![1, 2, 3, 4]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    commit_action(
        &mut parent,
        "checkpoint-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "remember this".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        &mut parent,
        "checkpoint-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    let item = CommittedAssistantItem::new(assistant_id.clone(), "remembered").unwrap();
    commit_action(
        &mut parent,
        "checkpoint-assistant",
        ReducerAction::CommitAssistantItem {
            attempt_id: attempt_id.clone(),
            item: item.clone(),
        },
        vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_id,
            text: item.text().to_owned(),
            continuation: item.continuation().cloned(),
        }],
    );
    commit_action(
        &mut parent,
        "checkpoint-transport",
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "checkpoint-terminal",
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id,
            outcome: codepursuit_core::ModelAttemptOutcome::Completed,
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "checkpoint-commit-start",
        ReducerAction::BeginTurnCommit,
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "checkpoint-commit",
        ReducerAction::CommitTurn,
        Vec::new(),
    );
    let summary = ContextSummary::new(ContextEpoch(1), 2, "remembered exchange")
        .unwrap()
        .with_compaction_metrics(
            vec![
                ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(321),
                    Some(12),
                    Some(21),
                    None,
                    Some(333),
                )
                .unwrap()
                .with_cache_creation_input_tokens(Some(42))
                .unwrap(),
            ],
            Some(37),
        );
    commit_action(
        &mut parent,
        "checkpoint-context",
        ReducerAction::CompactContext {
            summary: summary.clone(),
        },
        vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
    );
    let checkpoint_id = id("checkpoint-1", CheckpointId::new);
    let checkpoint = parent
        .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
        .unwrap();
    assert_eq!(
        parent
            .create_checkpoint(checkpoint_id.clone(), parent.projection().revision())
            .unwrap(),
        checkpoint
    );
    assert_eq!(
        parent.latest_checkpoint().unwrap(),
        Some(checkpoint.clone())
    );
    let parent_revision = parent.projection().revision();
    let parent_records = parent.records().len();
    drop(parent);

    let mut child =
        SqliteRuntimeJournal::fork_from_checkpoint(&path, checkpoint_id.clone(), child_id.clone())
            .unwrap();
    assert_eq!(child.projection().revision(), Revision(0));
    assert_eq!(child.projection().context_epoch().0, 2);
    assert_eq!(
        child.ledger().len(),
        checkpoint.ledger_entry_count() as usize
    );
    assert_eq!(
        child.lineage().unwrap().parent_checkpoint_id(),
        &checkpoint_id
    );
    commit_action(
        &mut child,
        "child-start",
        ReducerAction::StartTurn {
            turn_id: id("child-turn", TurnId::new),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: id("child-turn", TurnId::new),
            source: codepursuit_core::TurnInputSource::User,
            input: "child suffix".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let child_ledger_len = child.ledger().len();
    drop(child);

    let child = SqliteRuntimeJournal::open(&path, child_id).unwrap();
    assert_eq!(child.ledger().len(), child_ledger_len);
    assert_eq!(child.replay().unwrap().ledger, child.ledger());
    let reopened_summary = child
        .ledger()
        .iter()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => Some(summary),
            _ => None,
        })
        .expect("checkpoint retains the context summary");
    assert_eq!(reopened_summary.usage().len(), 1);
    assert_eq!(reopened_summary.usage()[0].input_tokens(), Some(321));
    assert_eq!(
        reopened_summary.usage()[0].cache_creation_input_tokens(),
        Some(42)
    );
    assert_eq!(reopened_summary.elapsed_millis(), Some(37));
    let parent = SqliteRuntimeJournal::open(&path, parent_id).unwrap();
    assert_eq!(parent.projection().revision(), parent_revision);
    assert_eq!(parent.records().len(), parent_records);
    assert!(
        parent
            .records()
            .iter()
            .flat_map(|record| record.events())
            .any(|record| matches!(
                record.event(),
                ReducerEvent::ContextCompacted { summary }
                    if summary.usage().first().and_then(ProviderUsage::cache_creation_input_tokens)
                        == Some(42)
            ))
    );
}

fn commit_completed_exchange(journal: &mut SqliteRuntimeJournal, name: &str) {
    commit_exchange_with_attachments(journal, name, Vec::new());
}

fn commit_exchange_with_attachments(
    journal: &mut SqliteRuntimeJournal,
    name: &str,
    attachments: Vec<InputAttachment>,
) {
    let turn_id = id(&format!("{name}-turn"), TurnId::new);
    let attempt_id = id(&format!("{name}-attempt"), ModelAttemptId::new);
    let item = CommittedAssistantItem::new(
        id(&format!("{name}-assistant"), AssistantItemId::new),
        format!("{name} answer"),
    )
    .unwrap();
    commit_action(
        journal,
        &format!("{name}-start"),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: format!("{name} question"),
            attachments,
        }],
    );
    commit_action(
        journal,
        &format!("{name}-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{name}-reply"),
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt_id.clone(),
            observation: None,
            continuation_offer: None,
            assistant_items: vec![item.clone()],
            proposals: Vec::new(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::completed(),
        },
        vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id,
            attempt_id,
            assistant_item_id: item.assistant_item_id().clone(),
            text: item.text().to_owned(),
            continuation: None,
        }],
    );
    commit_action(
        journal,
        &format!("{name}-begin-commit"),
        ReducerAction::BeginTurnCommit,
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{name}-commit"),
        ReducerAction::CommitTurn,
        Vec::new(),
    );
}

#[derive(Clone, Copy)]
enum PostflightCompactionFailure {
    MergedSummary,
    CandidateBytes,
    CandidateImages,
}

fn rejected_compaction_post_preflight_reopens(
    failure: PostflightCompactionFailure,
    observations: Vec<ProviderUsage>,
) {
    use codepursuit_core::{
        ContextBudget, ContextCompactionRejection, ContextCompiler, ContextError,
        MAX_CONTEXT_IMAGE_BYTES, MAX_INPUT_IMAGE_BYTES, ProviderEvent, RuntimeDriverError,
        UserInput,
    };

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("postflight-compaction.db");
    let session_id = id("postflight-compaction-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    commit_completed_exchange(&mut journal, "postflight-seed-first");
    let cas = directory.path().join("postflight-compaction.db.cas");
    let mut prospective = None;
    if matches!(failure, PostflightCompactionFailure::CandidateImages) {
        let summary = ContextSummary::new(ContextEpoch(1), 2, "keep this summary").unwrap();
        commit_action(
            &mut journal,
            "postflight-existing-summary",
            ReducerAction::CompactContext {
                summary: summary.clone(),
            },
            vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
        );
        commit_completed_exchange(&mut journal, "postflight-stable");
        journal.bind_cas_root(&cas).unwrap();
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(MAX_INPUT_IMAGE_BYTES, 0);
        let blob = MutationBlobInput::new(bytes, "image/png", CasSensitivity::Workspace).unwrap();
        let reference = journal.publish_input_attachment(&cas, &blob).unwrap();
        let image = |name| {
            InputAttachment::new(InputAttachmentPath::new(name).unwrap(), reference.clone())
                .unwrap()
        };
        commit_exchange_with_attachments(
            &mut journal,
            "postflight-seed-second",
            vec![image("a.png"), image("b.png")],
        );
        prospective = Some((
            id("pending-image-turn", TurnId::new),
            UserInput {
                text: "compare these".to_owned(),
                attachments: vec![image("c.png")],
            },
        ));
    } else {
        commit_completed_exchange(&mut journal, "postflight-seed-second");
    }
    let before = journal.projection().clone();
    let before_ledger = journal.ledger().to_vec();
    let before_records = journal.records().len();
    let before_sequence = journal.last_event_sequence();
    let mut ids = DeterministicIds::new("postflight-compaction").unwrap();
    let compiler = match failure {
        PostflightCompactionFailure::MergedSummary => ContextCompiler::default(),
        PostflightCompactionFailure::CandidateImages => ContextCompiler::default()
            .with_attachment_reader(journal.attachment_reader(&cas).unwrap().unwrap()),
        PostflightCompactionFailure::CandidateBytes => {
            ContextCompiler::new(Vec::new(), ContextBudget::new(4_096).unwrap())
        }
    };
    let mut driver = RuntimeDriver::with_context_compiler(compiler);
    let sizes: &[usize] = match failure {
        PostflightCompactionFailure::MergedSummary => &[32_768, 32_768],
        PostflightCompactionFailure::CandidateBytes => &[4_096],
        PostflightCompactionFailure::CandidateImages => &[32],
    };
    let expected_rejection = match failure {
        PostflightCompactionFailure::MergedSummary => ContextCompactionRejection::SummaryTooLarge,
        PostflightCompactionFailure::CandidateBytes
        | PostflightCompactionFailure::CandidateImages => {
            ContextCompactionRejection::CandidateContextBudgetExceeded
        }
    };
    let expected = match failure {
        PostflightCompactionFailure::CandidateImages => ContextError::ImageBudgetExceeded {
            required: 3 * MAX_INPUT_IMAGE_BYTES,
            available: MAX_CONTEXT_IMAGE_BYTES,
        },
        PostflightCompactionFailure::MergedSummary => ContextError::FragmentTooLarge {
            observed: 65_538,
            maximum: 65_536,
        },
        PostflightCompactionFailure::CandidateBytes => {
            let current_attempt = before.current_attempt().unwrap().id();
            let covered = before_ledger
                .iter()
                .position(|entry| {
                    matches!(
                        entry,
                        SemanticLedgerEntry::FinalAssistantItemCommitted { attempt_id, .. }
                            if attempt_id == current_attempt
                    )
                })
                .unwrap();
            let epoch = ContextEpoch(before.context_epoch().0 + 1);
            let mut candidate = before_ledger.clone();
            candidate.push(SemanticLedgerEntry::ContextSummaryCommitted {
                summary: ContextSummary::new(epoch, covered as u64, "s".repeat(4_096)).unwrap(),
            });
            let required = ContextCompiler::default()
                .compile(epoch, &candidate)
                .unwrap()
                .total_bytes();
            assert!(required > 4_096);
            ContextError::BudgetExceeded {
                required,
                available: 4_096,
            }
        }
    };

    if let Some((turn_id, input)) = &prospective {
        let error = RuntimeDriverError::Context(expected.clone());
        assert_eq!(
            driver
                .start_turn_step(&mut journal, &mut ids, turn_id.clone(), input.clone())
                .unwrap_err(),
            error
        );
        assert_eq!(
            driver
                .prepare_context_compaction_with_input(&journal, &mut ids, None, Some(input))
                .unwrap_err(),
            error
        );
        assert_eq!(journal.records().len(), before_records);
        assert_eq!(journal.projection(), &before);
    }
    // Exercise a caller that only supplies the next input at completion.
    let (prepared, request) = driver
        .prepare_context_compaction(&journal, &mut ids, None)
        .unwrap();
    let attempt_id = prepared.attempt_id().clone();
    let mut events = Vec::new();
    let mut item_ids = Vec::new();
    for (index, size) in sizes.iter().enumerate() {
        let item_id = id(&format!("postflight-summary-{index}"), AssistantItemId::new);
        events.push(ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item_id.clone(),
        });
        events.push(ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item_id.clone(),
            fragment: "s".repeat(*size),
        });
        events.push(ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item_id.clone(),
        });
        item_ids.push(item_id);
    }
    events.push(ProviderEvent::AssistantProposalAccepted {
        attempt_id: attempt_id.clone(),
        assistant_item_ids: item_ids,
        tool_call_ids: Vec::new(),
    });
    events.extend(
        observations
            .iter()
            .cloned()
            .map(|usage| ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage,
            }),
    );
    events.push(ProviderEvent::TransportEnded {
        attempt_id: attempt_id.clone(),
    });
    let models = codepursuit_core::ProviderRequestModels::new(
        ProviderModelIdentity::new("fixture").unwrap(),
        Some(ProviderModelIdentity::new("fixture-version").unwrap()),
    );
    events.push(ProviderEvent::Terminal {
        attempt_id: attempt_id.clone(),
        terminal: ProviderTerminal::completed().with_models(models.clone()),
    });
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }]);
    let completion = codepursuit_core::ProviderPort::send(&mut provider, request);
    assert_eq!(provider.transcript().len(), 1);
    assert_eq!(
        driver
            .complete_context_compaction(
                &mut journal,
                &mut ids,
                prepared,
                completion,
                prospective.as_ref().map(|(turn, input)| (turn, input)),
                Some(37),
            )
            .unwrap_err(),
        RuntimeDriverError::Context(expected)
    );

    assert_eq!(journal.records().len(), before_records + 1);
    let transaction = journal.records().last().unwrap();
    assert!(transaction.ledger().is_empty());
    assert!(matches!(
        transaction.events(),
        [record] if matches!(
            record.event(),
            ReducerEvent::FailedContextCompactionRecorded {
                attempt_id: recorded_attempt,
                models: Some(recorded_models),
                rejection,
                usage,
                elapsed_millis: Some(37),
            } if recorded_attempt == &attempt_id
                && recorded_models == &models
                && *rejection == expected_rejection
                && usage == &observations
        ) && record.durable_event_envelope().is_none()
    ));
    assert_eq!(journal.last_event_sequence().0, before_sequence.0 + 1);
    assert_eq!(journal.projection().revision().0, before.revision().0 + 1);
    assert_eq!(journal.projection().context_epoch(), before.context_epoch());
    assert_eq!(
        journal.projection().compacted_ledger_entries(),
        before.compacted_ledger_entries()
    );
    assert_eq!(journal.projection().current_turn(), before.current_turn());
    assert_eq!(journal.ledger(), before_ledger.as_slice());
    let expected_projection = journal.projection().clone();
    let expected_records = journal.records().to_vec();
    let expected_sequence = journal.last_event_sequence();
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.projection(), &expected_projection);
    assert_eq!(reopened.records(), expected_records);
    assert_eq!(reopened.last_event_sequence(), expected_sequence);
    assert_eq!(reopened.ledger(), before_ledger.as_slice());
    let replayed = reopened.replay().unwrap();
    assert_eq!(replayed.projection, expected_projection);
    assert_eq!(replayed.ledger, before_ledger);
}

fn postflight_usage(finality: UsageFinality) -> ProviderUsage {
    ProviderUsage::new(
        UsageSource::ProviderReported,
        finality,
        Some(321),
        Some(12),
        None,
        None,
        Some(333),
    )
    .unwrap()
}

#[test]
fn rejected_compaction_post_preflight_merged_summary_final_usage_reopens() {
    rejected_compaction_post_preflight_reopens(
        PostflightCompactionFailure::MergedSummary,
        vec![postflight_usage(UsageFinality::Final)],
    );
}

#[test]
fn rejected_compaction_post_preflight_candidate_final_usage_reopens() {
    rejected_compaction_post_preflight_reopens(
        PostflightCompactionFailure::CandidateBytes,
        vec![postflight_usage(UsageFinality::Final)],
    );
}

#[test]
fn rejected_compaction_post_preflight_images_record_final_usage_once_on_reopen() {
    rejected_compaction_post_preflight_reopens(
        PostflightCompactionFailure::CandidateImages,
        vec![postflight_usage(UsageFinality::Final)],
    );
}

#[test]
fn rejected_compaction_post_preflight_candidate_provisional_usage_reopens() {
    rejected_compaction_post_preflight_reopens(
        PostflightCompactionFailure::CandidateBytes,
        vec![postflight_usage(UsageFinality::Provisional)],
    );
}

#[test]
fn rejected_compaction_post_preflight_candidate_without_usage_reopens() {
    rejected_compaction_post_preflight_reopens(PostflightCompactionFailure::CandidateBytes, vec![]);
}

#[test]
fn checkpoint_and_fork_preserve_the_complete_workspace_binding_set() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("multi-workspace-checkpoint.db");
    let parent_id = id("multi-workspace-parent", SessionId::new);
    let child_id = id("multi-workspace-child", SessionId::new);
    let primary = WorkspaceRootBindingV1::new(
        id("z-primary", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
    );
    let linked = WorkspaceRootBindingV1::new(
        id("a-linked", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![4, 5, 6]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&primary).unwrap();
    parent.bind_workspace_root(&linked).unwrap();

    let checkpoint = parent
        .create_checkpoint(
            id("multi-workspace-checkpoint", CheckpointId::new),
            Revision(0),
        )
        .unwrap();
    assert_eq!(checkpoint.workspaces(), &[linked.clone(), primary.clone()]);
    assert_eq!(checkpoint.managed_mutation_count(), 0);

    let child = SqliteRuntimeJournal::fork_from_checkpoint(
        &path,
        checkpoint.checkpoint_id().clone(),
        child_id.clone(),
    )
    .unwrap();
    child.verify_workspace_root_binding(&primary).unwrap();
    child.verify_workspace_root_binding(&linked).unwrap();
    drop(child);

    let reopened = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    reopened.verify_workspace_root_binding(&primary).unwrap();
    reopened.verify_workspace_root_binding(&linked).unwrap();
    let raw = Connection::open(&path).unwrap();
    let checkpoint_bindings = raw
        .query_row(
            "SELECT count(*) FROM checkpoint_workspace_bindings WHERE checkpoint_id = ?1",
            [checkpoint.checkpoint_id().as_str()],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let child_bindings = raw
        .query_row(
            "SELECT count(*) FROM workspace_root_bindings WHERE session_id = ?1",
            [child_id.as_str()],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(checkpoint_bindings, 2);
    assert_eq!(child_bindings, 2);
}

#[test]
fn current_fork_keeps_complete_history_compaction_and_explicit_rewind_point() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("current-fork.db");
    let parent_id = id("current-parent", SessionId::new);
    let child_id = id("current-child", SessionId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("current-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![3, 2, 1]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(
            &session_descriptor()
                .with_service_tier(Some(ProviderServiceTier::new("priority").unwrap()))
                .with_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap())),
        )
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    let checkpoint = parent
        .create_checkpoint(id("explicit-rewind", CheckpointId::new), Revision(0))
        .unwrap();
    commit_completed_exchange(&mut parent, "before-fork");
    let summary = ContextSummary::new(ContextEpoch(1), 2, "before-fork exchange").unwrap();
    commit_action(
        &mut parent,
        "current-summary",
        ReducerAction::CompactContext {
            summary: summary.clone(),
        },
        vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
    );
    commit_completed_exchange(&mut parent, "after-summary");
    parent
        .update_model_settings_with_observation(
            ProviderModelIdentity::new("current-model").unwrap(),
            Some("high".to_owned()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    parent
        .update_collaboration_mode(SessionCollaborationMode::Plan)
        .unwrap();
    parent
        .update_response_language(Some("zh".to_owned()))
        .unwrap();
    let descriptor = parent.session_descriptor().unwrap().clone();
    let ledger = parent.ledger().to_vec();
    let projection = parent.projection().clone();
    let records = parent.records().to_vec();
    let counts = parent.durable_counts().unwrap();
    let latest_checkpoint = parent.latest_checkpoint().unwrap();

    parent
        .fork_current(child_id.clone(), projection.revision())
        .unwrap();
    let mut child = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    assert_eq!(parent.ledger(), ledger);
    assert_eq!(parent.projection(), &projection);
    assert_eq!(parent.records(), records);
    assert_eq!(parent.durable_counts().unwrap(), counts);
    assert_eq!(parent.latest_checkpoint().unwrap(), latest_checkpoint);
    assert_eq!(
        latest_checkpoint.unwrap().checkpoint_id(),
        checkpoint.checkpoint_id()
    );
    assert_eq!(child.ledger(), ledger);
    assert!(child.records().is_empty());
    assert_eq!(child.projection().revision(), Revision(0));
    assert_eq!(child.projection().context_epoch(), ContextEpoch(2));
    assert_eq!(child.projection().compacted_ledger_entries(), 2);
    assert_eq!(child.session_descriptor(), Some(&descriptor));
    child.verify_workspace_root_binding(&workspace).unwrap();
    assert_eq!(child.lineage().unwrap().parent_session_id(), &parent_id);
    let anchor_id = child.lineage().unwrap().parent_checkpoint_id().clone();
    assert!(matches!(
        parent.checkpoint(&anchor_id),
        Err(SqliteJournalError::CheckpointNotFound { .. })
    ));
    assert!(matches!(
        SqliteRuntimeJournal::fork_from_checkpoint(
            &path,
            anchor_id.clone(),
            id("hidden-anchor-child", SessionId::new)
        ),
        Err(SqliteJournalError::CheckpointNotFound { .. })
    ));
    assert!(matches!(
        parent.create_checkpoint(anchor_id, projection.revision()),
        Err(SqliteJournalError::CheckpointConflict { .. })
    ));
    parent
        .update_response_language(Some("en".to_owned()))
        .unwrap();
    parent
        .update_model_settings_with_observation(
            ProviderModelIdentity::new("later-parent-model").unwrap(),
            Some("low".to_owned()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    commit_completed_exchange(&mut parent, "parent-suffix");
    assert_eq!(child.ledger(), ledger);
    commit_completed_exchange(&mut child, "child-suffix");
    let child_ledger = child.ledger().to_vec();
    assert_eq!(parent.ledger().len(), ledger.len() + 2);
    assert_eq!(child_ledger.len(), ledger.len() + 2);
    assert_ne!(parent.ledger(), child_ledger);
    drop(child);
    let child = SqliteRuntimeJournal::open(&path, child_id).unwrap();
    assert_eq!(child.ledger(), child_ledger);
    assert_eq!(child.replay().unwrap().ledger, child_ledger);
    assert_eq!(child.session_descriptor(), Some(&descriptor));
    assert_eq!(child.latest_checkpoint().unwrap(), None);
}

#[test]
fn request_fork_keeps_exact_prefix_and_restores_accepted_input_as_draft() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("request-fork.db");
    let cas_root = directory.path().join("cas");
    let parent_id = id("request-parent", SessionId::new);
    let child_id = id("request-child", SessionId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("request-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![2, 8, 4]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    parent.bind_cas_root(&cas_root).unwrap();
    let checkpoint = parent
        .create_checkpoint(
            id("request-explicit-rewind", CheckpointId::new),
            Revision(0),
        )
        .unwrap();
    commit_completed_exchange(&mut parent, "request-u1");
    let summary = ContextSummary::new(ContextEpoch(1), 2, "retained early summary").unwrap();
    commit_action(
        &mut parent,
        "request-s1",
        ReducerAction::CompactContext {
            summary: summary.clone(),
        },
        vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
    );
    let prefix = parent.ledger().to_vec();
    let whole_blob = MutationBlobInput::new(
        b"original whole file".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let lines_blob = MutationBlobInput::new(
        b"accepted line two\n".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let skill_blob = MutationBlobInput::new(
        b"original skill".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let whole = InputAttachment::new(
        InputAttachmentPath::new("whole.txt").unwrap(),
        parent
            .publish_input_attachment(&cas_root, &whole_blob)
            .unwrap(),
    )
    .unwrap();
    let range = InputAttachmentLineRange::new(2, 2).unwrap();
    let lines = InputAttachment::new_with_range(
        InputAttachmentPath::new("lines.txt").unwrap(),
        Some(range),
        parent
            .publish_input_attachment(&cas_root, &lines_blob)
            .unwrap(),
    )
    .unwrap();
    let skill = InputAttachment::new(
        InputAttachmentPath::new("personal:skills/example/SKILL.md").unwrap(),
        parent
            .publish_input_attachment(&cas_root, &skill_blob)
            .unwrap(),
    )
    .unwrap();
    let original_material = parent
        .create_input_material(
            &cas_root,
            "request-material",
            "secret before / accepted text / secret after",
        )
        .unwrap();
    let accepted_material_blob = MutationBlobInput::new(
        b"accepted text".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let accepted_material = InputAttachment::new(
        InputAttachmentPath::material("request-material", 2).unwrap(),
        parent
            .publish_input_attachment(&cas_root, &accepted_material_blob)
            .unwrap(),
    )
    .unwrap();
    let input = "/skill example\n!this remains literal, unsent text\n完整的旧请求";
    commit_failed_request_with_guidance(
        &mut parent,
        "request-u2",
        codepursuit_core::TurnInputSource::User,
        input,
        vec![
            whole.clone(),
            lines.clone(),
            skill.clone(),
            accepted_material.clone(),
        ],
    );
    commit_completed_exchange(&mut parent, "request-u3");
    // Even a later summary covering only this early prefix must be excluded:
    // its text can contain knowledge learned after the chosen request.
    let summary = ContextSummary::new(
        ContextEpoch(2),
        prefix.len() as u64,
        "EXCLUDED late summary sentinel",
    )
    .unwrap();
    commit_action(
        &mut parent,
        "request-s2",
        ReducerAction::CompactContext {
            summary: summary.clone(),
        },
        vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
    );
    commit_failed_request_with_guidance(
        &mut parent,
        "request-goal",
        codepursuit_core::TurnInputSource::Goal,
        "automatic Goal continuation",
        Vec::new(),
    );
    parent
        .update_response_language(Some("zh".to_owned()))
        .unwrap();
    let descriptor = parent.session_descriptor().unwrap().clone();
    let requests = parent.fork_requests();
    let latest_checkpoint = parent.latest_checkpoint().unwrap();
    assert_eq!(
        latest_checkpoint.as_ref().unwrap().checkpoint_id(),
        checkpoint.checkpoint_id()
    );
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.input.as_str())
            .collect::<Vec<_>>(),
        vec!["request-u1 question", input, "request-u3 question"]
    );
    assert_eq!(requests[1].ledger_index, prefix.len());
    assert_eq!(requests[1].attachment_count, 4);
    assert!(
        requests
            .iter()
            .all(|request| request.session_id == parent_id
                && request.revision == parent.projection().revision())
    );
    let parent_draft = SessionInputDraft {
        version: 1,
        input: "parent composer".to_owned(),
        attachments: Vec::new(),
    };
    parent
        .save_input_draft(parent_draft.input.clone(), Vec::new())
        .unwrap();
    let queued = parent
        .enqueue_follow_up(
            "parent paused queue".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let goal_store = SessionGoalStore::open(&path).unwrap();
    let goal = goal_store
        .set(&parent_id, "parent active Goal", None)
        .unwrap();
    let parent_ledger = parent.ledger().to_vec();
    let parent_projection = parent.projection().clone();
    let parent_records = parent.records().to_vec();
    let expected_draft = SessionInputDraft {
        version: 1,
        input: input.to_owned(),
        attachments: vec![
            InputAttachmentSelection::whole_file(whole.path().clone()),
            InputAttachmentSelection::lines(
                lines.path().clone(),
                range,
                lines.blob().digest().clone(),
            ),
            InputAttachmentSelection::whole_file(skill.path().clone()),
            InputAttachmentSelection::from_accepted(&accepted_material).unwrap(),
        ],
    };
    let mut request = requests[1].clone();
    request.input = "forged UI preview".to_owned();
    request.attachment_count = 0;
    parent
        .fork_before_request(child_id.clone(), &request)
        .unwrap();
    let child = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    assert_eq!(child.ledger(), prefix);
    assert_eq!(child.projection().revision(), Revision(0));
    assert_eq!(child.projection().context_epoch(), ContextEpoch(3));
    assert_eq!(child.projection().compacted_ledger_entries(), 2);
    assert_eq!(child.session_descriptor(), Some(&descriptor));
    child.verify_workspace_root_binding(&workspace).unwrap();
    assert_eq!(child.input_draft().unwrap(), Some(expected_draft.clone()));
    assert!(child.input_materials().unwrap().is_empty());
    let restored = child
        .input_draft()
        .unwrap()
        .unwrap()
        .attachments
        .pop()
        .unwrap();
    let (source, range) = restored.material_source().unwrap();
    assert_eq!(source, accepted_material.blob());
    assert_ne!(source, &original_material.source_blob);
    assert_eq!(range, 0..b"accepted text".len());
    assert_eq!(
        child.read_cas_blob(&cas_root, source).unwrap(),
        b"accepted text"
    );
    assert!(child.records().is_empty());
    assert!(child.follow_up_queue().unwrap().is_empty());
    assert_eq!(goal_store.get(&child_id).unwrap(), None);
    assert_eq!(child.lineage().unwrap().parent_session_id(), &parent_id);
    assert_eq!(parent.ledger(), parent_ledger);
    assert_eq!(parent.projection(), &parent_projection);
    assert_eq!(parent.records(), parent_records);
    assert_eq!(parent.input_draft().unwrap(), Some(parent_draft));
    assert_eq!(parent.follow_up_queue().unwrap(), vec![queued]);
    assert_eq!(goal_store.get(&parent_id).unwrap(), Some(goal));
    assert_eq!(parent.latest_checkpoint().unwrap(), latest_checkpoint);
    assert_eq!(child.latest_checkpoint().unwrap(), None);
    assert!(matches!(
        parent.checkpoint(child.lineage().unwrap().parent_checkpoint_id()),
        Err(SqliteJournalError::CheckpointNotFound { .. })
    ));
    drop(child);
    let mut child = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    assert_eq!(child.replay().unwrap().ledger, prefix);
    assert_eq!(child.input_draft().unwrap(), Some(expected_draft));
    // An idempotent creation retry preserves subsequent child draft edits.
    child
        .save_input_draft("edited child draft".to_owned(), Vec::new())
        .unwrap();
    parent.fork_before_request(child_id, &request).unwrap();
    assert_eq!(
        child.input_draft().unwrap().unwrap().input,
        "edited child draft"
    );
    let empty_id = id("request-first-child", SessionId::new);
    parent
        .fork_before_request(empty_id.clone(), &requests[0])
        .unwrap();
    let empty = SqliteRuntimeJournal::open(&path, empty_id).unwrap();
    assert!(empty.ledger().is_empty());
    assert_eq!(empty.projection().compacted_ledger_entries(), 0);
    assert_eq!(empty.projection().context_epoch(), ContextEpoch(3));
    assert_eq!(
        empty.input_draft().unwrap().unwrap().input,
        "request-u1 question"
    );
}

fn commit_failed_request_with_guidance(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    source: codepursuit_core::TurnInputSource,
    input: &str,
    attachments: Vec<InputAttachment>,
) {
    let turn_id = id(&format!("{label}-turn"), TurnId::new);
    commit_action(
        journal,
        &format!("{label}-start"),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source,
            input: input.to_owned(),
            attachments,
        }],
    );
    commit_action(
        journal,
        &format!("{label}-guidance"),
        ReducerAction::AcceptTurnInputAndStartModelAttempt {
            turn_id: turn_id.clone(),
            attempt_id: id(&format!("{label}-attempt"), ModelAttemptId::new),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: codepursuit_core::TurnInputSource::User,
            input: format!("{label} guidance"),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        journal,
        &format!("{label}-fail"),
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
}

#[test]
fn request_fork_rejects_invalid_and_stale_targets_and_rolls_back_draft_failure() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("request-fork-rejections.db");
    let parent_id = id("request-rejections-parent", SessionId::new);
    let child_id = id("request-rejections-child", SessionId::new);
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("request-rejections-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![7, 2, 4]).unwrap(),
        ))
        .unwrap();
    commit_failed_request_with_guidance(
        &mut parent,
        "request-rejections-u1",
        codepursuit_core::TurnInputSource::User,
        "old request",
        Vec::new(),
    );
    commit_failed_request_with_guidance(
        &mut parent,
        "request-rejections-goal",
        codepursuit_core::TurnInputSource::Goal,
        "Goal request",
        Vec::new(),
    );
    let request = parent.fork_requests()[0].clone();
    for invalid_index in [1, 2, 3, parent.ledger().len()] {
        let mut invalid = request.clone();
        invalid.ledger_index = invalid_index;
        if let Some(SemanticLedgerEntry::UserInputAccepted { turn_id, .. }) =
            parent.ledger().get(invalid_index)
        {
            invalid.turn_id = turn_id.clone();
        }
        assert!(matches!(
            parent.fork_before_request(child_id.clone(), &invalid),
            Err(SqliteJournalError::ForkRequestInvalid)
        ));
    }
    let mut wrong_session = request.clone();
    wrong_session.session_id = id("different-session", SessionId::new);
    assert!(matches!(
        parent.fork_before_request(child_id.clone(), &wrong_session),
        Err(SqliteJournalError::ForkRequestInvalid)
    ));
    let mut wrong_turn = request.clone();
    wrong_turn.turn_id = id("different-turn", TurnId::new);
    assert!(matches!(
        parent.fork_before_request(child_id.clone(), &wrong_turn),
        Err(SqliteJournalError::ForkRequestInvalid)
    ));
    let mut stale_parent = SqliteRuntimeJournal::open(&path, parent_id.clone()).unwrap();
    commit_completed_exchange(&mut parent, "request-rejections-new");
    assert!(matches!(
        stale_parent.fork_before_request(child_id.clone(), &request),
        Err(SqliteJournalError::RevisionConflict { .. })
    ));
    let request = parent.fork_requests()[0].clone();
    assert!(matches!(
        parent.fork_before_request(parent_id, &request),
        Err(SqliteJournalError::SessionAlreadyExists { .. })
    ));
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_fork_draft BEFORE INSERT ON session_input_drafts
        BEGIN SELECT RAISE(ABORT, 'injected draft write failure'); END;",
    )
    .unwrap();
    assert!(
        parent
            .fork_before_request(child_id.clone(), &request)
            .is_err()
    );
    for table in ["checkpoints", "session_input_drafts"] {
        assert_eq!(
            raw.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    assert_eq!(
        raw.query_row("SELECT COUNT(*) FROM runtime_sessions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    raw.execute_batch("DROP TRIGGER reject_fork_draft").unwrap();
    parent
        .fork_before_request(child_id.clone(), &request)
        .unwrap();
    let child = SqliteRuntimeJournal::open(&path, child_id).unwrap();
    assert_eq!(child.input_draft().unwrap().unwrap().input, "old request");
}

#[test]
fn current_fork_of_empty_session_has_no_rewind_point_queue_goal_or_draft() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("empty-current-fork.db");
    let parent_id = id("empty-current-parent", SessionId::new);
    let child_id = id("empty-current-child", SessionId::new);
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    let workspace = WorkspaceRootBindingV1::new(
        id("empty-current-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![4, 5, 6]).unwrap(),
    );
    parent.bind_workspace_root(&workspace).unwrap();
    let draft = SessionInputDraft {
        version: 1,
        input: "parent draft".to_owned(),
        attachments: Vec::new(),
    };
    parent
        .save_input_draft(draft.input.clone(), draft.attachments.clone())
        .unwrap();
    let queued = parent
        .enqueue_follow_up(
            "parent queue".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let goal_store = SessionGoalStore::open(&path).unwrap();
    let goal = goal_store.set(&parent_id, "parent goal", None).unwrap();
    let original = rejected_input("fork-recovery", "fork-recovery-command", "parent recovery");
    let edit = recovery_edit(&original, "parent edit");
    parent.save_recovery_edit(&original, &edit).unwrap();
    parent.fork_current(child_id.clone(), Revision(0)).unwrap();
    let child = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    assert!(child.ledger().is_empty());
    assert_eq!(child.session_descriptor(), parent.session_descriptor());
    assert_eq!(parent.latest_checkpoint().unwrap(), None);
    assert_eq!(child.latest_checkpoint().unwrap(), None);
    assert_eq!(child.input_draft().unwrap(), None);
    assert_eq!(child.recovery_edit().unwrap(), None);
    assert!(child.recovered_inputs().unwrap().is_empty());
    assert!(child.follow_up_queue().unwrap().is_empty());
    assert_eq!(goal_store.get(&child_id).unwrap(), None);
    assert_eq!(parent.input_draft().unwrap(), Some(draft));
    assert_eq!(parent.recovery_edit().unwrap(), Some(edit));
    assert_eq!(parent.follow_up_queue().unwrap(), vec![queued]);
    assert_eq!(goal_store.get(&parent_id).unwrap(), Some(goal));
    let raw = Connection::open(&path).unwrap();
    assert_eq!(
        raw.query_row("SELECT purpose FROM checkpoints", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "fork"
    );
    assert!(
        raw.execute("UPDATE checkpoints SET purpose = 'unknown'", [])
            .is_err()
    );
    drop(child);
    let parent = SqliteRuntimeJournal::open(&path, parent_id).unwrap();
    assert_eq!(parent.latest_checkpoint().unwrap(), None);
    let child = SqliteRuntimeJournal::open(&path, child_id).unwrap();
    assert!(child.ledger().is_empty());
    assert_eq!(child.latest_checkpoint().unwrap(), None);
}

#[test]
fn current_fork_rejections_leave_no_partial_anchor_or_child() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("current-fork-rejections.db");
    let parent_id = id("fork-rejections-parent", SessionId::new);
    let child_id = id("fork-rejections-child", SessionId::new);
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    assert!(matches!(
        parent.fork_current(child_id.clone(), Revision(0)),
        Err(SqliteJournalError::CheckpointRequiresWorkspace)
    ));
    let workspace = WorkspaceRootBindingV1::new(
        id("fork-rejections-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![9, 8, 7]).unwrap(),
    );
    parent.bind_workspace_root(&workspace).unwrap();
    // A duplicate child ID fails after the anchor insertion and rolls it back.
    assert!(matches!(
        parent.fork_current(parent_id.clone(), Revision(0)),
        Err(SqliteJournalError::SessionAlreadyExists { .. })
    ));
    let mut stale = SqliteRuntimeJournal::open(&path, parent_id.clone()).unwrap();
    let turn_id = id("fork-rejections-turn", TurnId::new);
    commit_action(
        &mut parent,
        "fork-rejections-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "write a file".to_owned(),
            attachments: Vec::new(),
        }],
    );
    assert!(matches!(
        stale.fork_current(child_id.clone(), Revision(0)),
        Err(SqliteJournalError::RevisionConflict {
            expected: Revision(0),
            current: Revision(1)
        })
    ));
    assert!(matches!(
        stale.fork_current(child_id.clone(), Revision(1)),
        Err(SqliteJournalError::RevisionConflict {
            expected: Revision(1),
            current: Revision(0)
        })
    ));
    assert!(matches!(
        parent.fork_current(child_id.clone(), parent.projection().revision()),
        Err(SqliteJournalError::CheckpointNotStable)
    ));
    let cas_root = directory.path().join("current-fork-rejections.cas");
    prepare_backup_test_mutation(
        &mut parent,
        &turn_id,
        &workspace,
        &cas_root,
        "fork-rejections",
        ManagedMutationOperation::Create,
        false,
    );
    commit_action(
        &mut parent,
        "fork-rejections-fail",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    assert!(matches!(
        parent.fork_current(child_id, parent.projection().revision()),
        Err(SqliteJournalError::CheckpointHasUnsettledMutation)
    ));
    assert_eq!(parent.latest_checkpoint().unwrap(), None);
    let raw = Connection::open(&path).unwrap();
    assert_eq!(
        raw.query_row("SELECT count(*) FROM checkpoints", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        raw.query_row("SELECT count(*) FROM runtime_sessions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        raw.query_row("SELECT count(*) FROM runtime_projection", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        raw.query_row("SELECT count(*) FROM workspace_root_bindings", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        1
    );
}

#[test]
fn backup_validation_reads_finalized_mutation_beforeimages() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("finalized-backup.db");
    let cas_root = directory.path().join("finalized-backup.db.cas");
    let session_id = id("finalized-backup-session", SessionId::new);
    let turn_id = id("finalized-backup-turn", TurnId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("finalized-backup-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![4, 2, 1]).unwrap(),
    );
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_workspace_root(&workspace).unwrap();
    commit_action(
        &mut journal,
        "finalized-backup-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "replace an existing file".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let mutation_id = prepare_backup_test_mutation(
        &mut journal,
        &turn_id,
        &workspace,
        &cas_root,
        "finalized-backup",
        ManagedMutationOperation::Replace,
        true,
    );
    journal
        .record_managed_mutation_applied(
            id("finalized-backup-applied", CommandId::new),
            journal.projection().revision(),
            mutation_id.clone(),
            &workspace,
        )
        .unwrap();
    journal
        .finalize_managed_mutation(
            id("finalized-backup-finalized", CommandId::new),
            journal.projection().revision(),
            mutation_id.clone(),
            &workspace,
        )
        .unwrap();

    assert_eq!(
        validate_database_backup(&path, &cas_root).unwrap(),
        DatabaseBackupSummary {
            sessions: 1,
            blobs: 2,
            pending_mutations: 0,
        }
    );
    let backup_digest = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT digest FROM mutation_blob_refs
             WHERE session_id = ?1 AND mutation_id = ?2 AND role = 'backup'",
            params![session_id.as_str(), mutation_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    std::fs::remove_file(cas_root.join("objects").join(backup_digest)).unwrap();

    // Ordinary recovery intentionally checks live mutations; full backup
    // validation also verifies historical beforeimages after finalization.
    journal.startup_recovery_report(&cas_root).unwrap();
    assert!(matches!(
        validate_database_backup(&path, &cas_root),
        Err(SqliteJournalError::Cas { .. })
    ));
}

#[test]
fn session_delete_late_row_failure_rolls_back_finalized_mutation_and_cas_cleanup() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session-delete-rollback.db");
    let cas_root = directory.path().join("session-delete-rollback.db.cas");
    let session_id = id("session-delete-rollback-session", SessionId::new);
    let turn_id = id("session-delete-rollback-turn", TurnId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("session-delete-rollback-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![6, 2, 6, 4]).unwrap(),
    );
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_workspace_root(&workspace).unwrap();
    commit_action(
        &mut journal,
        "session-delete-rollback-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "replace a file before deleting this Session".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let mutation_id = prepare_backup_test_mutation(
        &mut journal,
        &turn_id,
        &workspace,
        &cas_root,
        "session-delete-rollback",
        ManagedMutationOperation::Replace,
        true,
    );
    journal
        .record_managed_mutation_applied(
            id("session-delete-rollback-applied", CommandId::new),
            journal.projection().revision(),
            mutation_id.clone(),
            &workspace,
        )
        .unwrap();
    journal
        .finalize_managed_mutation(
            id("session-delete-rollback-finalized", CommandId::new),
            journal.projection().revision(),
            mutation_id.clone(),
            &workspace,
        )
        .unwrap();

    let scope = SqliteRuntimeJournal::delete_scope(&path, &session_id).unwrap();
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let record_counts = preview.scope.record_counts.clone();
    let connection = Connection::open(&path).unwrap();
    let digests = {
        let mut statement = connection
            .prepare(
                "SELECT digest FROM mutation_blob_refs
                 WHERE session_id = ?1 AND mutation_id = ?2 ORDER BY digest",
            )
            .unwrap();
        statement
            .query_map(params![session_id.as_str(), mutation_id.as_str()], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(digests.len(), 2);
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM cas_blobs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
    for digest in &digests {
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM cas_blobs WHERE digest = ?1",
                    [digest],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            1
        );
    }
    for digest in &digests {
        assert!(cas_root.join("objects").join(digest).is_file());
    }
    drop(connection);

    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_session_delete_late
             BEFORE DELETE ON runtime_sessions
             BEGIN SELECT RAISE(ABORT, 'injected late session delete failure'); END;",
        )
        .unwrap();
    let error = SqliteRuntimeJournal::apply_session_delete(
        &path,
        &session_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected late session delete failure")
    );

    let connection = Connection::open(&path).unwrap();
    for (table, expected) in &record_counts {
        let sql = format!("SELECT count(*) FROM {table} WHERE session_id = ?1");
        let actual: i64 = connection
            .query_row(&sql, [session_id.as_str()], |row| row.get(0))
            .unwrap();
        assert_eq!(actual as u64, *expected, "rows in {table} rolled back");
    }
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM cas_blobs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
    for digest in &digests {
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM cas_blobs WHERE digest = ?1",
                    [digest],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            1
        );
    }
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM pending_session_delete", [], |row| row
                .get::<_, i64>(0),)
            .unwrap(),
        0
    );
    for digest in &digests {
        assert!(cas_root.join("objects").join(digest).is_file());
    }
    connection
        .execute_batch("DROP TRIGGER fail_session_delete_late")
        .unwrap();
    drop(connection);

    let pending = SqliteRuntimeJournal::apply_session_delete(
        &path,
        &session_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&path)
            .unwrap()
            .is_some()
    );
    let connection = Connection::open(&path).unwrap();
    for table in record_counts.keys() {
        let sql = format!("SELECT count(*) FROM {table} WHERE session_id = ?1");
        let actual: i64 = connection
            .query_row(&sql, [session_id.as_str()], |row| row.get(0))
            .unwrap();
        assert_eq!(actual, 0, "rows in {table} were deleted");
    }
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM cas_blobs", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(connection);
    for digest in &digests {
        assert!(cas_root.join("objects").join(digest).is_file());
    }
    let progress =
        SqliteRuntimeJournal::retry_session_delete_cas(&path, &cas_root, &pending.operation_id)
            .unwrap();
    assert_eq!(progress.removed_blobs, 2);
    assert_eq!(progress.remaining_cas_candidates, 0);
    assert!(!progress.pending);
    for digest in &digests {
        assert!(!cas_root.join("objects").join(digest).exists());
    }
    SqliteRuntimeJournal::finish_pending_session_delete(&path, &pending.operation_id).unwrap();
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&path)
            .unwrap()
            .is_none()
    );
}

#[test]
fn backup_validation_does_not_count_quiescent_conflicts_as_pending() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("conflict-backup.db");
    let cas_root = directory.path().join("conflict-backup.db.cas");
    let session_id = id("conflict-backup-session", SessionId::new);
    let turn_id = id("conflict-backup-turn", TurnId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("conflict-backup-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![3, 1, 4]).unwrap(),
    );
    let mut journal = SqliteRuntimeJournal::create(&path, session_id).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_workspace_root(&workspace).unwrap();
    commit_action(
        &mut journal,
        "conflict-backup-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "create a file that already exists".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let mutation_id = prepare_backup_test_mutation(
        &mut journal,
        &turn_id,
        &workspace,
        &cas_root,
        "conflict-backup",
        ManagedMutationOperation::Create,
        true,
    );
    let tool_intent = journal
        .projection()
        .managed_mutations()
        .iter()
        .find(|mutation| mutation.mutation_id() == &mutation_id)
        .unwrap()
        .tool_intent()
        .clone();
    journal
        .record_managed_mutation_conflict(
            id("conflict-backup-record-conflict", CommandId::new),
            journal.projection().revision(),
            mutation_id.clone(),
            &workspace,
            codepursuit_core::ManagedMutationConflictReason::ExpectedBaseChanged,
        )
        .unwrap();
    commit_action(
        &mut journal,
        "conflict-backup-effect-failed",
        ReducerAction::RecordToolEffectOutcome {
            attempt_id: tool_intent.attempt_id().clone(),
            tool_call_id: tool_intent.tool_call_id().clone(),
            intent_digest: tool_intent.intent_digest().clone(),
            effect_id: tool_intent.effect_id().clone(),
            outcome: EffectOutcome::Failed,
            result: None,
        },
        Vec::new(),
    );
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action: ReducerAction::CommitToolOutcome {
                attempt_id: tool_intent.attempt_id().clone(),
                tool_call_id: tool_intent.tool_call_id().clone(),
                intent_digest: tool_intent.intent_digest().clone(),
            },
        },
    )
    .unwrap();
    let outcome = match reduction.events() {
        [ReducerEvent::ToolOutcomeCommitted { outcome, .. }] => outcome.clone(),
        events => panic!("expected one committed tool outcome, got {events:?}"),
    };
    journal
        .commit(
            id("conflict-backup-commit-tool-outcome", CommandId::new),
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id: tool_intent.attempt_id().clone(),
                tool_call_id: tool_intent.tool_call_id().clone(),
                intent_digest: tool_intent.intent_digest().clone(),
                outcome,
            }],
        )
        .unwrap();

    assert_eq!(
        journal.projection().managed_mutation_status(&mutation_id),
        Some(codepursuit_core::ManagedMutationStatus::Conflict)
    );
    assert_eq!(
        validate_database_backup(&path, &cas_root).unwrap(),
        DatabaseBackupSummary {
            sessions: 1,
            blobs: 1,
            pending_mutations: 0,
        }
    );
}

#[test]
fn fork_reopens_a_rejected_proposal_from_the_parent_execution_event() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("rejected-proposal-fork.db");
    let parent_id = id("rejected-proposal-parent", SessionId::new);
    let child_id = id("rejected-proposal-child", SessionId::new);
    let turn_id = id("rejected-proposal-turn", TurnId::new);
    let attempt_id = id("rejected-proposal-attempt", ModelAttemptId::new);
    let tool_call_id = id("rejected-proposal-call", ToolCallId::new);
    let assistant_item_id = id("rejected-proposal-assistant", AssistantItemId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("rejected-proposal-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![5, 6, 7, 8]).unwrap(),
    );
    let proposal = ToolProposal::new(
        tool_call_id.clone(),
        "workspace.write",
        r#"{"path":"missing/file.py","content":"pass\n"}"#,
    )
    .unwrap();
    let rejection_message = "parent directory does not exist".to_owned();
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();

    commit_action(
        &mut parent,
        "rejected-proposal-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "write the file".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        &mut parent,
        "rejected-proposal-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-record",
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-assistant",
        ReducerAction::CommitAssistantItem {
            attempt_id: attempt_id.clone(),
            item: CommittedAssistantItem::new(assistant_item_id, "unable to write").unwrap(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-terminal-detail",
        ReducerAction::RecordProviderTerminalDetail {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-transport",
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-terminal",
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: attempt_id.clone(),
            outcome: codepursuit_core::ModelAttemptOutcome::Completed,
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-rejection",
        ReducerAction::CommitToolProposalRejection {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            message: rejection_message.clone(),
        },
        vec![SemanticLedgerEntry::ToolProposalRejected {
            turn_id: turn_id.clone(),
            attempt_id,
            tool_call_id: tool_call_id.clone(),
            proposal: proposal.clone(),
            message: rejection_message.clone(),
        }],
    );
    commit_action(
        &mut parent,
        "rejected-proposal-commit-start",
        ReducerAction::BeginTurnCommit,
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "rejected-proposal-commit",
        ReducerAction::CommitTurn,
        Vec::new(),
    );
    let checkpoint = parent
        .create_checkpoint(
            id("rejected-proposal-checkpoint", CheckpointId::new),
            parent.projection().revision(),
        )
        .unwrap();
    drop(parent);

    let child = SqliteRuntimeJournal::fork_from_checkpoint(
        &path,
        checkpoint.checkpoint_id().clone(),
        child_id.clone(),
    )
    .unwrap();
    let inherited = child
        .ledger()
        .iter()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::ToolProposalRejected {
                tool_call_id: inherited_call,
                proposal: inherited_proposal,
                message,
                ..
            } if inherited_call == &tool_call_id => {
                assert_eq!(message, &rejection_message);
                Some(inherited_proposal.clone())
            }
            _ => None,
        })
        .expect("inherited rejected proposal");
    assert_eq!(inherited, proposal);
    drop(child);
    let reopened = SqliteRuntimeJournal::open(&path, child_id).unwrap();
    assert_eq!(
        reopened.ledger(),
        reopened.replay().unwrap().ledger.as_slice()
    );
}

#[test]
fn session_names_survive_reopen_fork_and_backup_without_changing_history() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session-names.db");
    let backup = directory.path().join("session-names-backup.db");
    let parent_id = id("name-parent", SessionId::new);
    let child_id = id("name-child", SessionId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("name-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![1, 2, 3]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    assert_eq!(parent.session_name().unwrap(), None);
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    commit_completed_exchange(&mut parent, "name-history");
    parent
        .save_input_draft(
            "unsent draft".to_owned(),
            vec![InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("draft.txt").unwrap(),
            )],
        )
        .unwrap();
    let queued = parent
        .enqueue_follow_up(
            "queued input".to_owned(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let projection = parent.projection().clone();
    let records = parent.records().to_vec();
    let ledger = parent.ledger().to_vec();
    let descriptor = parent.session_descriptor().cloned();
    let cursor = parent.last_event_sequence();
    let counts = parent.durable_counts().unwrap();
    let draft = parent.input_draft().unwrap();
    let original_catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();

    parent.set_session_name(Some("  共享任务  ")).unwrap();
    assert_eq!(parent.session_name().unwrap().as_deref(), Some("共享任务"));
    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    assert_eq!(catalog[0].name(), Some("共享任务"));
    assert_eq!(catalog[0].session_id(), &parent_id);
    assert_eq!(catalog[0].revision(), original_catalog[0].revision());
    assert_eq!(catalog[0].cursor(), original_catalog[0].cursor());
    assert_eq!(catalog[0].model(), original_catalog[0].model());
    assert_eq!(catalog[0].lineage(), original_catalog[0].lineage());
    assert_eq!(
        catalog[0].last_activity_milliseconds(),
        original_catalog[0].last_activity_milliseconds()
    );
    assert_eq!(
        catalog[0].first_input_preview(),
        original_catalog[0].first_input_preview()
    );
    parent.set_session_name(Some("另一个名称")).unwrap();
    assert_eq!(
        parent.session_name().unwrap().as_deref(),
        Some("另一个名称")
    );
    parent.set_session_name(None).unwrap();
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&path).unwrap(),
        original_catalog
    );
    parent.set_session_name(Some("共享任务")).unwrap();
    drop(parent);

    let mut parent = SqliteRuntimeJournal::open(&path, parent_id.clone()).unwrap();
    assert_eq!(parent.session_name().unwrap().as_deref(), Some("共享任务"));
    assert_eq!(parent.projection(), &projection);
    assert_eq!(parent.records(), records);
    assert_eq!(parent.ledger(), ledger);
    assert_eq!(parent.session_descriptor(), descriptor.as_ref());
    assert_eq!(parent.last_event_sequence(), cursor);
    assert_eq!(parent.durable_counts().unwrap(), counts);
    assert_eq!(parent.input_draft().unwrap(), draft);
    assert_eq!(parent.follow_up_queue().unwrap(), vec![queued.clone()]);

    parent
        .fork_current(child_id.clone(), projection.revision())
        .unwrap();
    let child = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    assert_eq!(child.session_name().unwrap(), None);
    assert_eq!(child.ledger(), ledger);
    child.set_session_name(Some("共享任务")).unwrap();
    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    assert_eq!(catalog.len(), 2);
    assert!(catalog.iter().all(|entry| entry.name() == Some("共享任务")));
    assert_ne!(catalog[0].session_id(), catalog[1].session_id());
    assert_eq!(parent.projection(), &projection);
    assert_eq!(parent.records(), records);
    assert_eq!(parent.ledger(), ledger);
    assert_eq!(parent.last_event_sequence(), cursor);
    assert_eq!(parent.durable_counts().unwrap(), counts);
    assert_eq!(parent.input_draft().unwrap(), draft);
    assert_eq!(parent.follow_up_queue().unwrap(), vec![queued.clone()]);

    backup_database(&path, &backup).unwrap();
    let restored_parent = SqliteRuntimeJournal::open_read_only(&backup, parent_id.clone()).unwrap();
    let restored_child = SqliteRuntimeJournal::open_read_only(&backup, child_id).unwrap();
    assert_eq!(
        restored_parent.session_name().unwrap().as_deref(),
        Some("共享任务")
    );
    assert_eq!(
        restored_child.session_name().unwrap().as_deref(),
        Some("共享任务")
    );
    assert_eq!(restored_parent.projection(), &projection);
    assert_eq!(restored_parent.records(), records);
    assert_eq!(restored_parent.ledger(), ledger);
    assert_eq!(restored_parent.session_descriptor(), descriptor.as_ref());
    assert_eq!(restored_parent.input_draft().unwrap(), draft);
    assert_eq!(restored_parent.follow_up_queue().unwrap(), vec![queued]);
    assert_eq!(restored_parent.last_event_sequence(), cursor);
    assert_eq!(restored_child.ledger(), ledger);
    parent.set_session_name(None).unwrap();
    assert_eq!(parent.session_name().unwrap(), None);
    assert_eq!(child.session_name().unwrap().as_deref(), Some("共享任务"));
    drop(parent);
    assert_eq!(
        SqliteRuntimeJournal::open(&path, parent_id)
            .unwrap()
            .session_name()
            .unwrap(),
        None
    );
}

#[test]
fn session_name_validation_and_sqlite_abort_keep_the_previous_name() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session-name-validation.db");
    let session_id = id("name-validation", SessionId::new);
    let journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let boundary = "界".repeat(200);
    journal
        .set_session_name(Some(&format!("  {boundary}  ")))
        .unwrap();
    assert_eq!(
        journal.session_name().unwrap().as_deref(),
        Some(boundary.as_str())
    );
    let too_long = "界".repeat(201);
    for invalid in [
        "",
        "   ",
        "\nname",
        "name\t",
        "a\nb",
        "a\u{7f}b",
        "a\u{2028}b",
        "a\u{2029}b",
        &too_long,
    ] {
        assert!(matches!(
            journal.set_session_name(Some(invalid)),
            Err(SqliteJournalError::SessionNameInvalid)
        ));
        assert_eq!(
            journal.session_name().unwrap().as_deref(),
            Some(boundary.as_str())
        );
    }

    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_session_name BEFORE UPDATE OF name ON runtime_sessions
         WHEN NEW.name = 'blocked'
         BEGIN SELECT RAISE(ABORT, 'session name update rejected'); END;",
    )
    .unwrap();
    let error = journal.set_session_name(Some("blocked")).unwrap_err();
    assert!(error.to_string().contains("session name update rejected"));
    assert_eq!(
        journal.session_name().unwrap().as_deref(),
        Some(boundary.as_str())
    );
    drop(raw);
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(
        reopened.session_name().unwrap().as_deref(),
        Some(boundary.as_str())
    );
}

#[test]
fn read_only_catalog_lists_sorted_sessions_and_reopens_one_session() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("catalog.db");
    let parent_id = id("z-catalog-parent", SessionId::new);
    let child_id = id("a-catalog-child", SessionId::new);
    let checkpoint_id = id("catalog-checkpoint", CheckpointId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("catalog-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![9, 8, 7, 6]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    parent
        .create_checkpoint(checkpoint_id.clone(), Revision(0))
        .unwrap();
    drop(parent);

    let mut child =
        SqliteRuntimeJournal::fork_from_checkpoint(&path, checkpoint_id.clone(), child_id.clone())
            .unwrap();
    let turn_id = id("catalog-child-turn", TurnId::new);
    commit_action(
        &mut child,
        "catalog-child-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: codepursuit_core::TurnInputSource::User,
            input: format!("catalog child {}", "界".repeat(250)),
            attachments: Vec::new(),
        }],
    );
    let expected_projection = child.projection().clone();
    let expected_ledger = child.ledger().to_vec();
    let expected_cursor = child.last_event_sequence();
    let expected_last_activity = child
        .records()
        .last()
        .unwrap()
        .events()
        .last()
        .unwrap()
        .timestamp()
        .unix_milliseconds;

    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    assert_eq!(catalog.len(), 2);
    assert_eq!(catalog[0].session_id(), &child_id);
    assert_eq!(catalog[0].revision(), Revision(1));
    assert_eq!(catalog[0].cursor(), expected_cursor);
    assert_eq!(catalog[0].model(), Some("fixture-model"));
    assert_eq!(
        catalog[0].last_activity_milliseconds(),
        Some(expected_last_activity)
    );
    let preview = catalog[0].first_input_preview().unwrap();
    assert!(preview.starts_with("catalog child "));
    assert!(preview.ends_with('界'));
    assert_eq!(preview.chars().count(), 240);
    assert_eq!(
        catalog[0].lineage().unwrap().parent_session_id(),
        &parent_id
    );
    assert_eq!(
        catalog[0].lineage().unwrap().parent_checkpoint_id(),
        &checkpoint_id
    );
    assert_eq!(catalog[1].session_id(), &parent_id);
    assert_eq!(catalog[1].revision(), Revision(0));
    assert_eq!(catalog[1].cursor(), EventSequence(0));
    assert_eq!(catalog[1].lineage(), None);
    assert_eq!(catalog[1].model(), Some("fixture-model"));
    assert_eq!(catalog[1].last_activity_milliseconds(), None);
    assert_eq!(catalog[1].first_input_preview(), None);

    let reopened = SqliteRuntimeJournal::open_read_only(&path, child_id).unwrap();
    assert_eq!(reopened.projection(), &expected_projection);
    assert_eq!(reopened.ledger(), expected_ledger);
    assert_eq!(reopened.last_event_sequence(), expected_cursor);
}

fn collect_session_catalog_pages(
    reader: &SessionCatalogReader,
    direction: SessionCatalogDirection,
    limit: usize,
) -> Vec<SessionCatalogEntry> {
    let mut result = Vec::new();
    let mut cursor = None;
    loop {
        let page = reader.page(cursor.as_ref(), direction, limit).unwrap();
        assert!(page.entries.len() <= limit);
        if page.has_more {
            assert_eq!(page.entries.len(), limit);
        }
        let next = page.entries.last().map(SessionCatalogCursor::from_entry);
        result.extend(page.entries);
        if !page.has_more {
            break;
        }
        cursor = Some(next.expect("a nonempty page advances the cursor"));
    }
    result
}

fn create_session_catalog_pages_fixture(path: &std::path::Path) -> Vec<SessionId> {
    let ids: Vec<SessionId> = ('a'..='h')
        .map(|suffix| id(&format!("catalog-{suffix}"), SessionId::new))
        .collect();
    let long_input = format!("{}尾", "界".repeat(8200));

    // Five real local inputs yield projected activity; two Sessions stay empty.
    for (index, session_id) in ids.iter().take(7).enumerate() {
        let mut journal = if index == 0 {
            SqliteRuntimeJournal::create(path, session_id.clone()).unwrap()
        } else {
            SqliteRuntimeJournal::create_in_database(path, session_id.clone()).unwrap()
        };
        if index == 1 {
            journal.set_session_name(Some("原名称")).unwrap();
        }
        if index < 5 {
            let label = format!("catalog-input-{index}");
            let turn_id = id(&format!("{label}-turn"), TurnId::new);
            commit_action(
                &mut journal,
                &format!("{label}-command"),
                ReducerAction::StartTurn {
                    turn_id: turn_id.clone(),
                },
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: codepursuit_core::TurnInputSource::User,
                    input: if index == 1 {
                        long_input.clone()
                    } else {
                        format!("local input {index}")
                    },
                    attachments: Vec::new(),
                }],
            );
        }
    }
    let raw = Connection::open(path).unwrap();
    for (session_id, timestamp) in ids.iter().zip([200_i64, 200, 100, 100, -1]) {
        raw.execute(
            "UPDATE execution_events SET timestamp_milliseconds = ?1
             WHERE session_id = ?2 AND sequence =
                 (SELECT last_event_sequence FROM runtime_projection WHERE session_id = ?2)",
            params![timestamp, session_id.as_str()],
        )
        .unwrap();
    }
    drop(raw);
    ids
}

#[test]
fn session_catalog_pages_keep_snapshot_across_writes_and_reverse_null_ties() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session-catalog-pages.db");
    let ids = create_session_catalog_pages_fixture(&path);

    let original_list = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    let reader = SessionCatalogReader::open(&path).unwrap();
    // This reader is not queried until after the writes below: open itself
    // must fix the snapshot, rather than the first page or preview call.
    let dormant_reader = SessionCatalogReader::open(&path).unwrap();
    let original = collect_session_catalog_pages(&reader, SessionCatalogDirection::Forward, 2);
    assert_eq!(
        original
            .iter()
            .map(|entry| entry.session_id())
            .collect::<Vec<_>>(),
        ids[..7].iter().collect::<Vec<_>>()
    );
    let reverse = collect_session_catalog_pages(&reader, SessionCatalogDirection::Backward, 2);
    assert_eq!(reverse, original.iter().rev().cloned().collect::<Vec<_>>());
    for entry in &original {
        assert_eq!(
            reader.lookup(entry.session_id()).unwrap(),
            Some(entry.clone())
        );
        assert!(original_list.contains(entry));
    }
    assert_eq!(
        reader.lookup(&ids[1]).unwrap().unwrap().name(),
        Some("原名称")
    );
    assert_eq!(reader.preview(&ids[5]).unwrap(), None);
    assert_eq!(
        reader.preview(&ids[1]).unwrap(),
        Some(SessionFirstRequestPreview {
            text: "界".repeat(8192),
            truncated: true,
        })
    );
    assert_eq!(
        reader
            .lookup(&ids[1])
            .unwrap()
            .unwrap()
            .first_input_preview(),
        Some("界".repeat(240).as_str())
    );

    // These are separate writer connections while the original snapshot lives.
    let renamed = SqliteRuntimeJournal::open(&path, ids[1].clone()).unwrap();
    renamed.set_session_name(Some("新名称")).unwrap();
    drop(renamed);
    let mut activated = SqliteRuntimeJournal::open(&path, ids[5].clone()).unwrap();
    let turn_id = id("catalog-later-turn", TurnId::new);
    commit_action(
        &mut activated,
        "catalog-later-command",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: codepursuit_core::TurnInputSource::User,
            input: "新首问".to_owned(),
            attachments: Vec::new(),
        }],
    );
    drop(activated);
    drop(SqliteRuntimeJournal::create_in_database(&path, ids[7].clone()).unwrap());
    let raw = Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE execution_events SET timestamp_milliseconds = 300
         WHERE session_id = ?1 AND sequence =
             (SELECT last_event_sequence FROM runtime_projection WHERE session_id = ?1)",
        [ids[5].as_str()],
    )
    .unwrap();
    drop(raw);

    assert_eq!(
        collect_session_catalog_pages(&reader, SessionCatalogDirection::Forward, 2),
        original
    );
    assert_eq!(
        reader.lookup(&ids[1]).unwrap().unwrap().name(),
        Some("原名称")
    );
    assert_eq!(reader.preview(&ids[5]).unwrap(), None);
    assert_eq!(reader.lookup(&ids[7]).unwrap(), None);
    assert!(matches!(
        reader.preview(&ids[7]),
        Err(SqliteJournalError::SessionNotFound { session_id }) if session_id == ids[7]
    ));
    assert_eq!(
        collect_session_catalog_pages(&dormant_reader, SessionCatalogDirection::Backward, 3),
        reverse
    );
    assert_eq!(
        dormant_reader.lookup(&ids[1]).unwrap().unwrap().name(),
        Some("原名称")
    );
    assert_eq!(dormant_reader.preview(&ids[5]).unwrap(), None);
    assert_eq!(dormant_reader.lookup(&ids[7]).unwrap(), None);

    let fresh = SessionCatalogReader::open(&path).unwrap();
    let fresh_entries = collect_session_catalog_pages(&fresh, SessionCatalogDirection::Forward, 2);
    assert_eq!(fresh_entries[0].session_id(), &ids[5]);
    assert_eq!(fresh_entries.last().unwrap().session_id(), &ids[7]);
    assert_eq!(
        fresh.lookup(&ids[1]).unwrap().unwrap().name(),
        Some("新名称")
    );
    assert_eq!(
        fresh.preview(&ids[5]).unwrap(),
        Some(SessionFirstRequestPreview {
            text: "新首问".to_owned(),
            truncated: false,
        })
    );
    let mut fresh_list = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    fresh_list.sort_by(|a, b| {
        b.last_activity_milliseconds()
            .cmp(&a.last_activity_milliseconds())
            .then_with(|| a.session_id().as_str().cmp(b.session_id().as_str()))
    });
    assert_eq!(fresh_entries, fresh_list);
}

#[test]
fn session_catalog_combines_overlapping_pages_without_moving_cached_entries() {
    use SessionCatalogDirection::{Backward, Forward};

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("overlapping.db");
    let ids = create_session_catalog_pages_fixture(&path);
    let reader = SessionCatalogReader::open(&path).unwrap();
    let middle = reader
        .page_at_activity_edge(Some(100), true, Forward, 2)
        .unwrap();
    assert_eq!(middle.entries[0].session_id(), &ids[2]);
    let mixed = reader.page(None, Backward, 6).unwrap();
    assert_eq!(
        mixed
            .entries
            .iter()
            .map(|entry| entry.session_id())
            .collect::<Vec<_>>(),
        ids[1..7].iter().rev().collect::<Vec<_>>()
    );
    assert!(mixed.has_more);
    let all = reader.page(None, Forward, 7).unwrap();
    assert_eq!(&all.entries[2..4], &middle.entries);
    assert_eq!(
        all.entries[1..],
        mixed.entries.into_iter().rev().collect::<Vec<_>>()
    );
    assert!(!all.has_more);
}

#[test]
fn session_catalog_activity_edges_page_whole_timestamp_groups_in_both_directions() {
    use SessionCatalogDirection::{Backward, Forward};

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session-catalog-edges.db");
    let ids = create_session_catalog_pages_fixture(&path);
    let reader = SessionCatalogReader::open(&path).unwrap();
    let catalog = collect_session_catalog_pages(&reader, Forward, 2);
    assert_eq!(
        catalog
            .iter()
            .map(|entry| entry.session_id())
            .collect::<Vec<_>>(),
        ids[..7].iter().collect::<Vec<_>>()
    );

    // The fixture has activities [200, 200, 100, 100, -1, NULL, NULL].
    let cases: &[(Option<i64>, bool, SessionCatalogDirection, &[usize])] = &[
        (Some(100), true, Forward, &[2, 3, 4, 5, 6]),
        (Some(100), false, Forward, &[4, 5, 6]),
        (Some(100), true, Backward, &[3, 2, 1, 0]),
        (Some(100), false, Backward, &[1, 0]),
        (Some(-1), true, Forward, &[4, 5, 6]),
        (Some(-1), false, Forward, &[5, 6]),
        (Some(-1), true, Backward, &[4, 3, 2, 1, 0]),
        (Some(-1), false, Backward, &[3, 2, 1, 0]),
        (None, true, Forward, &[5, 6]),
        (None, false, Forward, &[]),
        (None, true, Backward, &[6, 5, 4, 3, 2, 1, 0]),
        (None, false, Backward, &[4, 3, 2, 1, 0]),
    ];
    for &(activity, inclusive, direction, indexes) in cases {
        let expected: Vec<_> = indexes
            .iter()
            .map(|&index| catalog[index].clone())
            .collect();
        let mut page = reader
            .page_at_activity_edge(activity, inclusive, direction, 2)
            .unwrap();
        let mut offset = 0;
        loop {
            let end = (offset + 2).min(expected.len());
            assert_eq!(
                page.entries,
                expected[offset..end],
                "activity={activity:?} inclusive={inclusive} direction={direction:?} offset={offset}"
            );
            assert_eq!(
                page.has_more,
                end < expected.len(),
                "activity={activity:?} inclusive={inclusive} direction={direction:?} offset={offset}"
            );
            if !page.has_more {
                break;
            }
            let cursor = SessionCatalogCursor::from_entry(page.entries.last().unwrap());
            page = reader.page(Some(&cursor), direction, 2).unwrap();
            offset = end;
        }
    }

    let zero_limit = reader
        .page_at_activity_edge(Some(100), true, Forward, 0)
        .unwrap();
    assert!(zero_limit.entries.is_empty());
    assert!(zero_limit.has_more);
    let empty = reader
        .page_at_activity_edge(None, false, Forward, 0)
        .unwrap();
    assert!(empty.entries.is_empty());
    assert!(!empty.has_more);
}

#[test]
fn session_catalog_keeps_the_latest_user_request_its_own_reply_and_pending_work() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("resume.db");
    let session = id("checkout", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session.clone()).unwrap();
    commit_completed_exchange(&mut journal, "rounding");
    commit_completed_exchange(&mut journal, "stdin");
    journal
        .save_input_draft("private draft".into(), Vec::new())
        .unwrap();
    journal
        .enqueue_follow_up(
            "private queue".into(),
            Vec::new(),
            Vec::new(),
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    let reader = SessionCatalogReader::open(&path).unwrap();
    journal.save_input_draft(String::new(), Vec::new()).unwrap();
    commit_failed_request_with_guidance(
        &mut journal,
        "later",
        codepursuit_core::TurnInputSource::User,
        "new import",
        Vec::new(),
    );

    let row = reader.lookup(&session).unwrap().unwrap();
    assert_eq!(row.first_input_preview(), Some("rounding question"));
    assert_eq!(row.latest_input_preview(), Some("stdin question"));
    assert!(row.has_draft());
    assert_eq!(row.queued_inputs(), 1);
    let preview = reader.resume_preview(&session).unwrap().unwrap();
    assert_eq!(preview.first.text, "rounding question");
    assert_eq!(preview.latest.as_deref(), Some("stdin question"));
    assert_eq!(preview.reply.as_deref(), Some("stdin answer"));
    assert!(preview.check.is_none());

    let fresh = SessionCatalogReader::open(&path).unwrap();
    let row = fresh.lookup(&session).unwrap().unwrap();
    assert_eq!(row.latest_input_preview(), Some("later guidance"));
    assert_eq!(row.last_event_kind(), Some("TurnFailed"));
    assert!(!row.has_draft());
    let preview = fresh.resume_preview(&session).unwrap().unwrap();
    assert_eq!(preview.latest.as_deref(), Some("later guidance"));
    assert_eq!(preview.reply, None);
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&path).unwrap(),
        vec![row]
    );
}

#[test]
fn first_request_preview_reads_bounded_first_local_input_without_writes() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("first-request-preview.db");
    let parent_id = id("preview-parent", SessionId::new);
    let child_id = id("preview-child", SessionId::new);
    let boundary_id = id("preview-boundary", SessionId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("preview-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![7, 8, 9]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    commit_completed_exchange(&mut parent, "preview-parent-history");
    let inherited = parent.ledger().to_vec();
    parent
        .fork_current(child_id.clone(), parent.projection().revision())
        .unwrap();
    let mut child = SqliteRuntimeJournal::open(&path, child_id.clone()).unwrap();
    assert_eq!(child.ledger(), inherited);
    assert!(child.records().is_empty());
    assert_eq!(
        SqliteRuntimeJournal::first_request_preview(&path, child_id.clone()).unwrap(),
        None
    );
    let reader = SessionCatalogReader::open(&path).unwrap();
    assert_eq!(reader.preview(&child_id).unwrap(), None);
    assert_eq!(
        reader
            .lookup(&child_id)
            .unwrap()
            .unwrap()
            .first_input_preview(),
        None
    );
    drop(reader);

    let catalog_prefix = "界".repeat(240);
    let mut boundary_text = format!("{catalog_prefix}标记-240-之后🧭");
    boundary_text.push_str(&"🙂".repeat(8191 - boundary_text.chars().count()));
    boundary_text.push('界');
    assert_eq!(boundary_text.chars().count(), 8192);
    let long_input = format!("{boundary_text}🧩unread suffix");
    // The guidance command sorts before the start command by ID; revision order
    // must still select the original input.
    commit_failed_request_with_guidance(
        &mut child,
        "preview-local",
        codepursuit_core::TurnInputSource::User,
        &long_input,
        Vec::new(),
    );

    let mut boundary =
        SqliteRuntimeJournal::create_in_database(&path, boundary_id.clone()).unwrap();
    boundary
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    commit_failed_request_with_guidance(
        &mut boundary,
        "preview-exact-boundary",
        codepursuit_core::TurnInputSource::User,
        &boundary_text,
        Vec::new(),
    );
    let child_projection = child.projection().clone();
    let child_records = child.records().to_vec();
    let child_ledger = child.ledger().to_vec();
    let child_counts = child.durable_counts().unwrap();
    let child_cursor = child.last_event_sequence();
    drop(boundary);
    drop(child);
    drop(parent);

    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    let catalog_child = catalog
        .iter()
        .find(|entry| entry.session_id() == &child_id)
        .unwrap();
    assert_eq!(
        catalog_child.first_input_preview(),
        Some(catalog_prefix.as_str())
    );
    let before = std::fs::read(&path).unwrap();

    assert_eq!(
        SqliteRuntimeJournal::first_request_preview(&path, parent_id).unwrap(),
        Some(SessionFirstRequestPreview {
            text: "preview-parent-history question".to_owned(),
            truncated: false,
        })
    );
    assert_eq!(
        SqliteRuntimeJournal::first_request_preview(&path, child_id.clone()).unwrap(),
        Some(SessionFirstRequestPreview {
            text: boundary_text.clone(),
            truncated: true,
        })
    );
    assert!(boundary_text.contains("标记-240-之后🧭"));
    assert_eq!(
        SqliteRuntimeJournal::first_request_preview(&path, boundary_id).unwrap(),
        Some(SessionFirstRequestPreview {
            text: boundary_text,
            truncated: false,
        })
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(SqliteRuntimeJournal::list_sessions(&path).unwrap(), catalog);
    let reopened = SqliteRuntimeJournal::open_read_only(&path, child_id).unwrap();
    assert_eq!(reopened.projection(), &child_projection);
    assert_eq!(reopened.records(), child_records);
    assert_eq!(reopened.ledger(), child_ledger);
    assert_eq!(reopened.durable_counts().unwrap(), child_counts);
    assert_eq!(reopened.last_event_sequence(), child_cursor);
}

#[test]
fn first_request_preview_reports_missing_session_or_database_without_creating_or_writing() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("first-request-missing.db");
    let session_id = id("preview-missing", SessionId::new);
    assert!(matches!(
        SqliteRuntimeJournal::first_request_preview(&path, session_id.clone()),
        Err(SqliteJournalError::DatabaseNotFound { .. })
    ));
    assert!(matches!(
        SessionCatalogReader::open(&path),
        Err(SqliteJournalError::DatabaseNotFound { .. })
    ));
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

    drop(SqliteRuntimeJournal::create(&path, id("preview-present", SessionId::new)).unwrap());
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        SqliteRuntimeJournal::first_request_preview(&path, session_id.clone()),
        Err(SqliteJournalError::SessionNotFound { session_id: found }) if found == session_id
    ));
    let reader = SessionCatalogReader::open(&path).unwrap();
    assert_eq!(reader.lookup(&session_id).unwrap(), None);
    assert!(matches!(
        reader.preview(&session_id),
        Err(SqliteJournalError::SessionNotFound { session_id: found }) if found == session_id
    ));
    drop(reader);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn read_only_catalog_reports_saved_model_settings_and_descriptor_free_sessions() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("catalog-settings.db");
    let empty_id = id("a-catalog-empty", SessionId::new);
    let saved_id = id("z-catalog-settings", SessionId::new);
    drop(SqliteRuntimeJournal::create(&path, empty_id.clone()).unwrap());
    let mut saved = SqliteRuntimeJournal::create_in_database(&path, saved_id.clone()).unwrap();
    saved
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    saved
        .update_model_settings_with_observation(
            ProviderModelIdentity::new("saved-model").unwrap(),
            Some("high".to_owned()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    drop(saved);
    let database_bytes = std::fs::read(&path).unwrap();

    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    assert_eq!(catalog.len(), 2);
    assert_eq!(catalog[0].session_id(), &empty_id);
    assert_eq!(catalog[0].model(), None);
    assert_eq!(catalog[1].session_id(), &saved_id);
    assert_eq!(catalog[1].model(), Some("saved-model"));
    for entry in &catalog {
        assert_eq!(entry.revision(), Revision(0));
        assert_eq!(entry.cursor(), EventSequence(0));
        assert_eq!(entry.last_activity_milliseconds(), None);
        assert_eq!(entry.first_input_preview(), None);
    }
    assert_eq!(std::fs::read(&path).unwrap(), database_bytes);
}

#[test]
fn read_only_catalog_activity_uses_the_projected_event_sequence() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("catalog-activity.db");
    let session_id = id("catalog-activity", SessionId::new);
    create_public_private_fixture(&path, &session_id);
    let raw = Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE execution_events SET timestamp_milliseconds = CASE
             WHEN sequence = (SELECT last_event_sequence FROM runtime_projection)
                 THEN -1234
             ELSE 9000
         END",
        [],
    )
    .unwrap();
    drop(raw);

    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].session_id(), &session_id);
    assert_eq!(catalog[0].last_activity_milliseconds(), Some(-1234));
    assert_eq!(catalog[0].first_input_preview(), Some("public/private"));
}

#[test]
fn read_only_catalog_rejects_missing_projection_or_last_event() {
    for (sql, expected_detail) in [
        (
            "DELETE FROM runtime_projection",
            "has no runtime projection",
        ),
        (
            "DELETE FROM execution_events
             WHERE sequence = (SELECT last_event_sequence FROM runtime_projection)",
            "projection references missing event",
        ),
    ] {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("catalog-missing-row.db");
        create_public_private_fixture(&path, &id("catalog-missing-row", SessionId::new));
        let raw = Connection::open(&path).unwrap();
        raw.pragma_update(None, "foreign_keys", "OFF").unwrap();
        raw.execute(sql, []).unwrap();
        drop(raw);
        let database_bytes = std::fs::read(&path).unwrap();

        let error = SqliteRuntimeJournal::list_sessions(&path).unwrap_err();
        assert!(matches!(error, SqliteJournalError::CorruptDatabase { .. }));
        assert!(error.to_string().contains(expected_detail));
        assert_eq!(std::fs::read(&path).unwrap(), database_bytes);
    }
}

#[test]
fn read_only_catalog_rejects_malformed_saved_descriptor_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("catalog-malformed-descriptor.db");
    drop(SqliteRuntimeJournal::create(&path, id("catalog-malformed", SessionId::new)).unwrap());
    let raw = Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE runtime_sessions SET descriptor_json = '{invalid'",
        [],
    )
    .unwrap();
    drop(raw);
    let database_bytes = std::fs::read(&path).unwrap();

    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&path),
        Err(SqliteJournalError::Codec { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), database_bytes);
}

#[test]
fn read_only_catalog_rejects_a_missing_database_without_creating_files() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("catalog-missing.db");
    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&path),
        Err(SqliteJournalError::DatabaseNotFound { .. })
    ));
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn existing_database_create_makes_an_empty_unrelated_session() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("fresh-session.db");
    let parent_id = id("fresh-parent", SessionId::new);
    let fresh_id = id("fresh-child", SessionId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("fresh-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![7, 7, 7]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&path, parent_id.clone()).unwrap();
    parent
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    commit_action(
        &mut parent,
        "fresh-parent-start",
        ReducerAction::StartTurn {
            turn_id: id("fresh-parent-turn", TurnId::new),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: id("fresh-parent-turn", TurnId::new),
            source: codepursuit_core::TurnInputSource::User,
            input: "parent history must stay here".to_owned(),
            attachments: Vec::new(),
        }],
    );
    let parent_projection = parent.projection().clone();
    let parent_records = parent.records().to_vec();
    let parent_ledger = parent.ledger().to_vec();
    let parent_counts = parent.durable_counts().unwrap();
    drop(parent);

    let mut fresh = SqliteRuntimeJournal::create_in_database(&path, fresh_id.clone()).unwrap();
    fresh
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    fresh.bind_workspace_root(&workspace).unwrap();
    assert_eq!(fresh.projection().revision(), Revision(0));
    assert_eq!(fresh.last_event_sequence(), EventSequence(0));
    assert!(fresh.records().is_empty());
    assert!(fresh.ledger().is_empty());
    assert_eq!(fresh.lineage(), None);
    assert_eq!(fresh.session_descriptor(), Some(&session_descriptor()));
    assert_eq!(fresh.durable_counts().unwrap().commands, 0);
    assert_eq!(fresh.durable_counts().unwrap().events, 0);
    assert_eq!(fresh.durable_counts().unwrap().ledger_entries, 0);
    assert_eq!(fresh.durable_counts().unwrap().projection_rows, 1);
    assert_eq!(fresh.latest_checkpoint().unwrap(), None);
    drop(fresh);

    let reopened_parent = SqliteRuntimeJournal::open(&path, parent_id).unwrap();
    assert_eq!(reopened_parent.projection(), &parent_projection);
    assert_eq!(reopened_parent.records(), parent_records);
    assert_eq!(reopened_parent.ledger(), parent_ledger);
    assert_eq!(reopened_parent.durable_counts().unwrap(), parent_counts);
    let reopened_fresh = SqliteRuntimeJournal::open(&path, fresh_id.clone()).unwrap();
    assert_eq!(reopened_fresh.lineage(), None);
    assert!(reopened_fresh.records().is_empty());
    assert!(reopened_fresh.ledger().is_empty());
    assert_eq!(reopened_fresh.latest_checkpoint().unwrap(), None);

    let before_catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    let duplicate = match SqliteRuntimeJournal::create_in_database(&path, fresh_id) {
        Ok(_) => panic!("duplicate Session ID must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(
        duplicate,
        SqliteJournalError::SessionAlreadyExists { .. }
    ));
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&path).unwrap(),
        before_catalog
    );
}

#[test]
fn existing_database_create_rejects_missing_database() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("missing.db");
    let error = match SqliteRuntimeJournal::create_in_database(
        &path,
        id("fresh-missing", SessionId::new),
    ) {
        Ok(_) => panic!("missing database must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, SqliteJournalError::DatabaseNotFound { .. }));
}

#[test]
fn on_disk_open_applies_and_reports_required_sqlite_configuration() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runtime.db");
    let session_id = id("config-session", SessionId::new);

    let journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let diagnostics = journal.diagnostics().unwrap();
    assert_eq!(diagnostics.journal_mode, "wal");
    assert_eq!(diagnostics.synchronous, 2);
    assert!(diagnostics.foreign_keys);
    assert_eq!(diagnostics.busy_timeout_ms, SQLITE_BUSY_TIMEOUT_MS);
    assert_eq!(diagnostics.database_schema_version, DATABASE_SCHEMA_VERSION);
    drop(journal);

    let raw = Connection::open(&path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        DATABASE_SCHEMA_VERSION
    );
    drop(raw);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    let reopened_diagnostics = reopened.diagnostics().unwrap();
    assert_eq!(reopened_diagnostics.journal_mode, "wal");
    assert_eq!(reopened_diagnostics.synchronous, 2);
    assert!(reopened_diagnostics.foreign_keys);
    assert_eq!(reopened_diagnostics.busy_timeout_ms, SQLITE_BUSY_TIMEOUT_MS);
    assert_eq!(reopened.projection().revision(), Revision(0));
    assert_eq!(reopened.last_event_sequence().0, 0);
}

#[test]
fn one_command_commits_atomically_and_exact_retry_survives_reopen() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runtime.db");
    let session_id = id("atomic-session", SessionId::new);
    let turn_id = id("atomic-turn", TurnId::new);
    let command_id = id("atomic-command", CommandId::new);
    drop(SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap());
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, "hello");

    assert_eq!(
        journal
            .commit(
                command_id.clone(),
                Revision(0),
                reduction.clone(),
                ledger.clone(),
            )
            .unwrap(),
        JournalCommit::Committed
    );
    assert_eq!(journal.projection(), reduction.state());
    assert_eq!(journal.records().len(), 1);
    assert_eq!(journal.ledger(), ledger);
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.projection(), reduction.state());
    assert_eq!(&reopened.replay().unwrap().projection, reduction.state());
    let before = reopened.durable_counts().unwrap();
    assert_eq!(
        reopened
            .commit(command_id, Revision(0), reduction, ledger)
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    assert_eq!(reopened.durable_counts().unwrap(), before);
}

#[test]
fn exact_retry_from_a_stale_connection_refreshes_authoritative_runtime_state() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("stale-exact-retry.db");
    let session_id = id("stale-exact-session", SessionId::new);
    let turn_id = id("stale-exact-turn", TurnId::new);
    let command_id = id("stale-exact-command", CommandId::new);
    let mut writer = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let mut stale = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    let (reduction, ledger) = start_turn(writer.projection(), &turn_id, "authoritative");

    writer
        .commit(
            command_id.clone(),
            Revision(0),
            reduction.clone(),
            ledger.clone(),
        )
        .unwrap();
    let attempt_id = id("stale-exact-authoritative-attempt", ModelAttemptId::new);
    commit_action(
        &mut writer,
        "stale-exact-authoritative-second-command",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    assert_eq!(writer.projection().revision(), Revision(2));
    assert_eq!(stale.projection().revision(), Revision(0));
    assert_eq!(
        stale
            .commit(command_id, Revision(0), reduction, ledger)
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    assert_eq!(stale.projection(), writer.projection());
    assert_eq!(stale.records(), writer.records());
    assert_eq!(stale.ledger(), writer.ledger());
    assert_eq!(stale.last_event_sequence(), writer.last_event_sequence());

    commit_action(
        &mut stale,
        "stale-exact-next-command",
        ReducerAction::RecordProviderTransportEnded { attempt_id },
        Vec::new(),
    );
    assert_eq!(stale.projection().revision(), Revision(3));
}

#[test]
fn command_identity_and_authoritative_revision_fail_closed() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runtime.db");
    let session_id = id("conflict-session", SessionId::new);
    let turn_id = id("conflict-turn", TurnId::new);
    let command_id = id("conflict-command", CommandId::new);
    let mut first = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let mut stale = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    let (reduction, ledger) = start_turn(first.projection(), &turn_id, "original");
    first
        .commit(
            command_id.clone(),
            Revision(0),
            reduction.clone(),
            ledger.clone(),
        )
        .unwrap();

    let conflicting_ledger = vec![SemanticLedgerEntry::UserInputAccepted {
        turn_id: turn_id.clone(),
        source: codepursuit_core::TurnInputSource::User,
        input: "different".to_owned(),
        attachments: Vec::new(),
    }];
    let conflict = RuntimeJournal::commit(
        &mut first,
        command_id.clone(),
        Revision(0),
        reduction,
        conflicting_ledger,
    )
    .unwrap_err();
    assert!(matches!(
        conflict.kind(),
        RuntimePortErrorKind::CommandIdConflict { command_id: observed }
            if observed == &command_id
    ));
    let before_alternative = first.durable_counts().unwrap();
    let alternate_turn = id("alternate-conflict-turn", TurnId::new);
    let alternate_initial = SessionState::new(session_id.clone());
    let (alternate_reduction, alternate_ledger) = start_turn(
        &alternate_initial,
        &alternate_turn,
        "self-consistent alternative",
    );
    assert!(matches!(
        first.commit(
            command_id,
            Revision(0),
            alternate_reduction,
            alternate_ledger
        ),
        Err(SqliteJournalError::CommandIdConflict { .. })
    ));
    assert_eq!(first.durable_counts().unwrap(), before_alternative);

    let stale_turn = id("stale-turn", TurnId::new);
    let stale_command = id("stale-command", CommandId::new);
    let (stale_reduction, stale_ledger) = start_turn(stale.projection(), &stale_turn, "stale");
    let stale_error = RuntimeJournal::commit(
        &mut stale,
        stale_command,
        Revision(0),
        stale_reduction,
        stale_ledger,
    )
    .unwrap_err();
    assert_eq!(
        stale_error.kind(),
        &RuntimePortErrorKind::RevisionConflict {
            expected: Revision(0),
            current: Revision(1)
        }
    );
    drop(first);
    drop(stale);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.records().len(), 1);
    assert_eq!(reopened.projection().revision(), Revision(1));
}

#[test]
fn local_provider_descriptor_roundtrips_with_origin_field_name() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("local-provider-descriptor.db");
    let session_id = id("local-provider-descriptor-session", SessionId::new);
    let descriptor = SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("custom").unwrap(),
            ProviderEndpointV1::new("http://[::1]:11434", "/v1", "local-provider-destination")
                .unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("chat_completions", "current").unwrap(),
            ProviderModelIdentity::new("local-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("local-transport").unwrap(),
        ),
        "{}",
    )
    .unwrap();
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor).unwrap();
    drop(journal);

    let raw = Connection::open(&path).unwrap();
    let stored: String = raw
        .query_row(
            "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
            [session_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["origin"], "http://[::1]:11434");
    assert!(stored.get("tls_origin").is_none());
    drop(raw);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.session_descriptor(), Some(&descriptor));
}

#[test]
fn saved_service_tier_is_optional_and_strictly_decoded() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("service-tier-descriptor.db");
    let session_id = id("service-tier-descriptor", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    drop(journal);

    let raw = Connection::open(&path).unwrap();
    let stored: String = raw
        .query_row(
            "SELECT descriptor_json FROM runtime_sessions WHERE session_id = ?1",
            [session_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert!(stored.get("service_tier").is_none());
    assert!(stored.get("anthropic_speed").is_none());
    assert!(
        SqliteRuntimeJournal::read_session_descriptor(&path, session_id.clone())
            .unwrap()
            .service_tier()
            .is_none()
    );
    assert!(
        SqliteRuntimeJournal::read_session_descriptor(&path, session_id.clone())
            .unwrap()
            .anthropic_speed()
            .is_none()
    );

    for value in [
        serde_json::json!(""),
        serde_json::json!("bad tier"),
        serde_json::json!(null),
        serde_json::json!(7),
        serde_json::json!("x".repeat(65)),
    ] {
        for field in ["service_tier", "anthropic_speed"] {
            let mut invalid = stored.clone();
            invalid[field] = value.clone();
            raw.execute(
                "UPDATE runtime_sessions SET descriptor_json = ?2 WHERE session_id = ?1",
                params![session_id.as_str(), invalid.to_string()],
            )
            .unwrap();
            assert!(
                SqliteRuntimeJournal::read_session_descriptor(&path, session_id.clone()).is_err()
            );
        }
    }
}

#[test]
fn schema_31_database_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("schema-31.db");
    let backup = directory.path().join("schema-31-backup.db");
    let session_id = id("schema-31", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal
        .save_input_draft(
            "original draft".to_owned(),
            vec![InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("original.png").unwrap(),
            )],
        )
        .unwrap();
    drop(journal);
    let raw = Connection::open(&database).unwrap();
    raw.pragma_update(None, "user_version", 31).unwrap();
    let draft = || {
        raw.query_row(
        "SELECT version, input, attachments_json FROM session_input_drafts WHERE session_id = ?1",
        [session_id.as_str()],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
    ).unwrap()
    };
    let before = draft();
    assert!(matches!(
        SqliteRuntimeJournal::open(&database, session_id.clone()),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 31,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    assert!(matches!(
        backup_database(&database, &backup),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 31,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    assert!(!backup.exists());
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        31
    );
    assert_eq!(draft(), before);
}

#[test]
fn goal_start_requires_the_current_schema_and_an_existing_session_revision() {
    for sql in [
        "ALTER TABLE session_goals DROP COLUMN created_after_revision",
        "UPDATE session_goals SET created_after_revision = 999",
    ] {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("invalid-goal.db");
        let session_id = id("goal-boundary", SessionId::new);
        drop(SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap());
        codepursuit_storage::SessionGoalStore::open(&database)
            .unwrap()
            .set(&session_id, "Review the project", None)
            .unwrap();
        Connection::open(&database)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        assert!(
            matches!(
                SqliteRuntimeJournal::open(&database, session_id),
                Err(SqliteJournalError::CorruptDatabase { .. })
            ),
            "{sql}"
        );
    }
}

#[test]
fn schema_32_to_34_databases_are_rejected_without_rewrite() {
    for version in [32, 33, 34] {
        assert_previous_database_is_preserved(version);
    }
}

fn assert_previous_database_is_preserved(version: u32) {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("previous.db");
    let backup = directory.path().join("previous-backup.db");
    let session_id = id("previous", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal
        .save_input_draft("original draft".to_owned(), Vec::new())
        .unwrap();
    drop(journal);
    let raw = Connection::open(&database).unwrap();
    raw.execute_batch("ALTER TABLE session_goals DROP COLUMN created_after_revision;")
        .unwrap();
    if version < 34 {
        raw.execute_batch(
            "ALTER TABLE background_coding_tasks DROP COLUMN parent_acknowledged_at_milliseconds;",
        )
        .unwrap();
    }
    if version == 32 {
        raw.execute_batch("ALTER TABLE runtime_sessions DROP COLUMN name;")
            .unwrap();
    }
    raw.pragma_update(None, "user_version", version).unwrap();
    drop(raw);
    let before = std::fs::read(&database).unwrap();

    assert!(matches!(
        SqliteRuntimeJournal::open(&database, session_id.clone()),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed,
            supported: DATABASE_SCHEMA_VERSION
        }) if observed == version
    ));
    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&database),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed,
            supported: DATABASE_SCHEMA_VERSION
        }) if observed == version
    ));
    assert!(matches!(
        backup_database(&database, &backup),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed,
            supported: DATABASE_SCHEMA_VERSION
        }) if observed == version
    ));
    assert!(!backup.exists());
    assert_eq!(std::fs::read(&database).unwrap(), before);
    let raw = Connection::open(&database).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        version
    );
    assert_eq!(
        raw.query_row(
            "SELECT input FROM session_input_drafts WHERE session_id = ?1",
            [session_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "original draft"
    );
}

#[test]
fn schema_19_database_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join("schema-19-database.db");
    let session_id = id("schema-19-session", SessionId::new);
    drop(SqliteRuntimeJournal::create(&database_path, session_id.clone()).unwrap());
    let raw = Connection::open(&database_path).unwrap();
    raw.pragma_update(None, "user_version", 19).unwrap();
    drop(raw);

    assert!(matches!(
        SqliteRuntimeJournal::open(&database_path, session_id),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed: 19, .. })
    ));
    let raw = Connection::open(&database_path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        19
    );
}

#[test]
fn schema_20_database_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join("schema-20-database.db");
    let session_id = id("schema-20-session", SessionId::new);
    drop(SqliteRuntimeJournal::create(&database_path, session_id.clone()).unwrap());
    let raw = Connection::open(&database_path).unwrap();
    raw.pragma_update(None, "user_version", 20).unwrap();
    drop(raw);

    assert!(matches!(
        SqliteRuntimeJournal::open(&database_path, session_id),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed: 20, .. })
    ));
    let raw = Connection::open(&database_path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        20
    );
}

#[test]
fn schema_27_database_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("schema-27-database.db");
    let session_id = id("schema-27-session", SessionId::new);
    drop(SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap());
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch("DROP TABLE mcp_result_artifacts; PRAGMA user_version = 27;")
        .unwrap();
    drop(raw);
    for result in [
        SqliteRuntimeJournal::open(&path, session_id.clone()),
        SqliteRuntimeJournal::open_read_only(&path, session_id),
    ] {
        assert!(matches!(
            result,
            Err(SqliteJournalError::UnsupportedDatabaseSchema {
                observed: 27,
                supported: DATABASE_SCHEMA_VERSION
            })
        ));
    }
    let raw = Connection::open(&path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        27
    );
    let count: u32 = raw
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'mcp_result_artifacts'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn schema_25_database_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("schema-25-database.db");
    let session_id = id("schema-25-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let spec = research_task_spec("schema-25-task", "research-schema-25-child");
    journal.prepare_background_research_task(&spec).unwrap();
    journal
        .record_background_research_task_terminal(
            &spec.task_id,
            BackgroundResearchTaskState::Completed,
            r#"{"summary":"keep this result"}"#,
        )
        .unwrap();
    drop(journal);

    let raw = Connection::open(&path).unwrap();
    let current_sql: String = raw
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'background_research_tasks'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let effect_unique = "UNIQUE(session_id, attempt_id, effect_id)";
    assert!(current_sql.contains(effect_unique));
    let legacy_sql = current_sql.replacen(
        effect_unique,
        "UNIQUE(session_id, child_session_id), UNIQUE(session_id, attempt_id, effect_id)",
        1,
    );
    raw.execute_batch("ALTER TABLE background_research_tasks RENAME TO research_tasks_v26")
        .unwrap();
    raw.execute_batch(&legacy_sql).unwrap();
    raw.execute_batch(
        "INSERT INTO background_research_tasks SELECT * FROM research_tasks_v26;
         DROP TABLE research_tasks_v26;
         CREATE INDEX background_research_tasks_live
             ON background_research_tasks(session_id, state)
             WHERE state IN ('running', 'stop_requested');
         PRAGMA user_version = 25;",
    )
    .unwrap();
    let schema_facts = |connection: &Connection| {
        let mut statement = connection
            .prepare(
                "SELECT type, name, sql FROM sqlite_schema
                 WHERE tbl_name = 'background_research_tasks' ORDER BY type, name",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let stored_task = |connection: &Connection| -> String {
        connection
            .query_row(
                "SELECT json_array(session_id, task_id, child_session_id, turn_id, attempt_id,
                    tool_call_id, effect_id, intent_digest, objective, model, effort, state,
                    terminal_json, created_at_milliseconds, updated_at_milliseconds)
                 FROM background_research_tasks WHERE session_id = ?1 AND task_id = ?2",
                params![session_id.as_str(), spec.task_id],
                |row| row.get(0),
            )
            .unwrap()
    };
    let before_schema = schema_facts(&raw);
    let before_task = stored_task(&raw);
    assert!(before_schema.iter().any(|(_, name, sql)| {
        name == "background_research_tasks"
            && sql
                .as_deref()
                .unwrap()
                .contains("UNIQUE(session_id, child_session_id)")
    }));
    drop(raw);

    assert!(matches!(
        SqliteRuntimeJournal::open(&path, session_id.clone()),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 25,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    assert!(matches!(
        SqliteRuntimeJournal::open_read_only(&path, session_id.clone()),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 25,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&path),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 25,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    assert!(matches!(
        validate_database_backup(&path, &directory.path().join("unused.cas")),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 25,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    let raw = Connection::open(&path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        25
    );
    assert_eq!(schema_facts(&raw), before_schema);
    assert_eq!(stored_task(&raw), before_task);
}

#[test]
fn newer_database_schema_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join("newer-database.db");
    let session_id = id("schema-session", SessionId::new);
    drop(SqliteRuntimeJournal::create(&database_path, session_id.clone()).unwrap());
    let raw = Connection::open(&database_path).unwrap();
    raw.pragma_update(None, "user_version", DATABASE_SCHEMA_VERSION + 1)
        .unwrap();
    drop(raw);
    let error = match SqliteRuntimeJournal::open(&database_path, session_id.clone()) {
        Err(error) => error,
        Ok(_) => panic!("a newer database schema must not open"),
    };
    assert!(matches!(
        error,
        SqliteJournalError::UnsupportedDatabaseSchema { observed, .. }
            if observed == DATABASE_SCHEMA_VERSION + 1
    ));
    let message = error.to_string();
    assert!(message.contains(&format!("This build requires {DATABASE_SCHEMA_VERSION}")));
    assert!(message.contains("codepursuit backup with the build that created it"));
    assert!(message.contains("--version"));
    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&database_path),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed, .. })
            if observed == DATABASE_SCHEMA_VERSION + 1
    ));
    let raw = Connection::open(&database_path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        DATABASE_SCHEMA_VERSION + 1
    );
}

#[test]
fn schema_17_database_is_rejected_without_rewrite() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join("older-database.db");
    let session_id = id("older-schema-session", SessionId::new);
    drop(SqliteRuntimeJournal::create(&database_path, session_id.clone()).unwrap());
    let raw = Connection::open(&database_path).unwrap();
    raw.pragma_update(None, "user_version", 17).unwrap();
    drop(raw);
    let error = match SqliteRuntimeJournal::open(&database_path, session_id) {
        Err(error) => error,
        Ok(_) => panic!("an older database schema must not open without a migration"),
    };
    assert!(matches!(
        error,
        SqliteJournalError::UnsupportedDatabaseSchema { observed, .. }
            if observed == 17
    ));
    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&database_path),
        Err(SqliteJournalError::UnsupportedDatabaseSchema { observed, .. })
            if observed == 17
    ));
    let raw = Connection::open(&database_path).unwrap();
    assert!(
        database_path.exists(),
        "unsupported database remains in place"
    );
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        17
    );
}

#[test]
fn foreign_database_identity_is_never_relabelled() {
    let directory = TempDir::new().unwrap();
    let identity_path = directory.path().join("foreign-identity.db");
    let identity_session = id("identity-session", SessionId::new);
    drop(SqliteRuntimeJournal::create(&identity_path, identity_session.clone()).unwrap());
    let raw = Connection::open(&identity_path).unwrap();
    raw.pragma_update(None, "application_id", 0).unwrap();
    drop(raw);
    assert!(matches!(
        SqliteRuntimeJournal::open(&identity_path, identity_session),
        Err(SqliteJournalError::UnsupportedDatabaseIdentity { observed: 0, .. })
    ));
    assert!(matches!(
        SqliteRuntimeJournal::list_sessions(&identity_path),
        Err(SqliteJournalError::UnsupportedDatabaseIdentity { observed: 0, .. })
    ));
    let raw = Connection::open(&identity_path).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA application_id", [], |row| row.get::<_, i32>(0))
            .unwrap(),
        0
    );
}

#[test]
fn writer_lock_and_schema_identity_constraints_fail_without_partial_state() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("constraints.db");
    let session_id = id("constraint-session", SessionId::new);
    let command_id = id("constraint-command", CommandId::new);
    let turn_id = id("constraint-turn", TurnId::new);
    drop(SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap());
    let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, "constraint");

    let lock = Connection::open(&path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(
        journal.commit(
            command_id.clone(),
            Revision(0),
            reduction.clone(),
            ledger.clone(),
        ),
        Err(SqliteJournalError::Busy { .. })
    ));
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(journal.projection().revision(), Revision(0));
    assert_eq!(journal.durable_counts().unwrap().commands, 0);

    journal
        .commit(command_id.clone(), Revision(0), reduction, ledger)
        .unwrap();
    drop(journal);
    let raw = Connection::open(&path).unwrap();
    raw.pragma_update(None, "foreign_keys", "ON").unwrap();
    let existing_event_id: String = raw
        .query_row("SELECT event_id FROM execution_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(
        raw.execute(
            "INSERT INTO runtime_commands(
                 session_id, command_id, base_revision, next_revision, event_count, ledger_count
             ) VALUES (?1, ?2, 1, 2, 1, 0)",
            rusqlite::params![session_id.as_str(), command_id.as_str()],
        )
        .is_err()
    );
    assert!(
        raw.execute(
            "INSERT INTO execution_events(
                 session_id, sequence, event_id, command_id, ordinal, turn_id,
                 timestamp_milliseconds, timestamp_source, payload_json
             ) VALUES (?1, 2, 'orphan-event', 'missing-command', 0, ?2, 0, 'test', '{}')",
            rusqlite::params![session_id.as_str(), turn_id.as_str()],
        )
        .is_err()
    );
    assert!(
        raw.execute(
            "INSERT INTO execution_events(
                 session_id, sequence, event_id, command_id, ordinal, turn_id,
                 timestamp_milliseconds, timestamp_source, payload_json
             ) VALUES (?1, 1, 'duplicate-sequence', ?2, 1, ?3, 0, 'test', '{}')",
            rusqlite::params![session_id.as_str(), command_id.as_str(), turn_id.as_str()],
        )
        .is_err()
    );
    assert!(
        raw.execute(
            "INSERT INTO execution_events(
                 session_id, sequence, event_id, command_id, ordinal, turn_id,
                 timestamp_milliseconds, timestamp_source, payload_json
             ) VALUES (?1, 2, ?2, ?3, 1, ?4, 0, 'test', '{}')",
            rusqlite::params![
                session_id.as_str(),
                existing_event_id,
                command_id.as_str(),
                turn_id.as_str()
            ],
        )
        .is_err()
    );
    drop(raw);
    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.durable_counts().unwrap().commands, 1);
    assert_eq!(reopened.durable_counts().unwrap().events, 1);
}

#[test]
fn reopen_rejects_foreign_key_orphans_written_by_an_untrusted_connection() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("foreign-key-orphan.db");
    let session_id = id("orphan-session", SessionId::new);
    let turn_id = id("orphan-turn", TurnId::new);
    drop(SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap());

    let raw = Connection::open(&path).unwrap();
    raw.pragma_update(None, "foreign_keys", "OFF").unwrap();
    assert_eq!(
        raw.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        0
    );
    raw.execute(
        "INSERT INTO execution_events(
             session_id, sequence, event_id, command_id, ordinal, turn_id,
             timestamp_milliseconds, timestamp_source, payload_json
         ) VALUES (?1, 99, 'orphan-event', 'missing-command', 0, ?2, 0, 'untrusted', '{}')",
        rusqlite::params![session_id.as_str(), turn_id.as_str()],
    )
    .unwrap();
    drop(raw);

    // Unprojected recovery rows do not require a full foreign-key scan just
    // to list Session metadata. Opening the Session still validates them.
    let catalog = SqliteRuntimeJournal::list_sessions(&path).unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].session_id(), &session_id);
    assert_eq!(catalog[0].cursor(), EventSequence(0));
    assert_eq!(catalog[0].last_activity_milliseconds(), None);

    let error = match SqliteRuntimeJournal::open(&path, session_id) {
        Err(error) => error,
        Ok(_) => panic!("orphan recovery rows must fail closed"),
    };
    assert!(matches!(error, SqliteJournalError::CorruptDatabase { .. }));
    assert!(error.to_string().contains("foreign-key violation"));
    let raw = Connection::open(&path).unwrap();
    assert_eq!(
        raw.query_row(
            "SELECT COUNT(*) FROM execution_events WHERE event_id = 'orphan-event'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
}

#[test]
fn current_recovery_codec_rejects_unknown_fields_instead_of_discarding_them() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("unknown-field.db");
    let session_id = id("unknown-field-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let turn_id = id("unknown-field-turn", TurnId::new);
    let (reduction, ledger) = start_turn(journal.projection(), &turn_id, "unknown");
    journal
        .commit(
            id("unknown-field-command", CommandId::new),
            Revision(0),
            reduction,
            ledger,
        )
        .unwrap();
    drop(journal);

    let raw = Connection::open(&path).unwrap();
    let payload: String = raw
        .query_row("SELECT payload_json FROM execution_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    payload["payload"]["unexpected"] = serde_json::json!(true);
    raw.execute(
        "UPDATE execution_events SET payload_json = ?1",
        [serde_json::to_string(&payload).unwrap()],
    )
    .unwrap();
    drop(raw);
    assert!(matches!(
        SqliteRuntimeJournal::open(&path, session_id),
        Err(SqliteJournalError::Codec { .. })
    ));
}

#[test]
fn reopen_checks_child_counts_per_command_including_empty_ledgers() {
    let directory = TempDir::new().unwrap();
    for (name, change) in [
        (
            "event",
            "UPDATE execution_events SET command_id = 'public-private-turn-command', ordinal = 1
             WHERE sequence = 2",
        ),
        (
            "ledger",
            "UPDATE semantic_ledger SET command_id = 'public-private-attempt-command'
             WHERE command_id = 'public-private-turn-command'",
        ),
        (
            "declared-empty",
            "INSERT INTO semantic_ledger(session_id, command_id, ordinal, payload_json)
             SELECT session_id, 'public-private-attempt-command', 0, payload_json
             FROM semantic_ledger WHERE command_id = 'public-private-turn-command'",
        ),
    ] {
        let path = directory.path().join(format!("{name}.db"));
        let session_id = id("command-children", SessionId::new);
        create_public_private_fixture(&path, &session_id);
        let raw = Connection::open(&path).unwrap();
        assert_eq!(raw.execute(change, []).unwrap(), 1);
        drop(raw);

        assert!(
            matches!(
                SqliteRuntimeJournal::open(&path, session_id),
                Err(SqliteJournalError::CorruptDatabase { detail }) if detail.contains("row counts")
            ),
            "{name}"
        );
    }
}

#[test]
fn persisted_public_event_identity_never_relabels_or_regenerates_on_reopen() {
    #[derive(Clone, Copy)]
    enum Tamper {
        FutureSchema,
        DigestVersion,
        DifferentEvent,
        MissingTuple,
        PrivateForged,
    }

    let directory = TempDir::new().unwrap();
    for (index, tamper) in [
        Tamper::FutureSchema,
        Tamper::DigestVersion,
        Tamper::DifferentEvent,
        Tamper::MissingTuple,
        Tamper::PrivateForged,
    ]
    .into_iter()
    .enumerate()
    {
        let path = directory.path().join(format!("public-tamper-{index}.db"));
        let session_id = id(&format!("public-tamper-session-{index}"), SessionId::new);
        create_public_private_fixture(&path, &session_id);
        let raw = Connection::open(&path).unwrap();
        assert!(
            raw.execute(
                "UPDATE execution_events SET public_event_schema_major = 1
                 WHERE sequence = 3",
                [],
            )
            .is_err(),
            "the all-or-none tuple must be enforced by SQLite"
        );
        match tamper {
            Tamper::FutureSchema => {
                raw.execute(
                    "UPDATE execution_events SET public_event_schema_minor = ?1 WHERE sequence = 1",
                    [DURABLE_EVENT_SCHEMA_VERSION.minor.saturating_add(1)],
                )
                .unwrap();
            }
            Tamper::DigestVersion => {
                raw.execute(
                    "UPDATE execution_events SET public_digest_input_version = 2 WHERE sequence = 1",
                    [],
                )
                .unwrap();
            }
            Tamper::DifferentEvent => {
                raw.execute(
                    "UPDATE execution_events
                     SET public_event_json = (
                         SELECT public_event_json FROM execution_events WHERE sequence = 2
                     ) WHERE sequence = 1",
                    [],
                )
                .unwrap();
            }
            Tamper::MissingTuple => {
                raw.execute(
                    "UPDATE execution_events
                     SET public_event_schema_major = NULL,
                         public_event_schema_minor = NULL,
                         public_digest_input_version = NULL,
                         public_event_json = NULL
                     WHERE sequence = 1",
                    [],
                )
                .unwrap();
            }
            Tamper::PrivateForged => {
                raw.execute(
                    "UPDATE execution_events
                     SET public_event_schema_major = (
                             SELECT public_event_schema_major FROM execution_events WHERE sequence = 1
                         ),
                         public_event_schema_minor = (
                             SELECT public_event_schema_minor FROM execution_events WHERE sequence = 1
                         ),
                         public_digest_input_version = (
                             SELECT public_digest_input_version FROM execution_events WHERE sequence = 1
                         ),
                         public_event_json = (
                             SELECT public_event_json FROM execution_events WHERE sequence = 1
                         )
                     WHERE sequence = 3",
                    [],
                )
                .unwrap();
            }
        }
        drop(raw);

        let error = match SqliteRuntimeJournal::open(&path, session_id) {
            Err(error) => error,
            Ok(_) => panic!("tampered public Durable Event metadata must fail closed"),
        };
        match tamper {
            Tamper::FutureSchema => assert!(matches!(
                error,
                SqliteJournalError::UnsupportedPublicDurableEventSchema { observed, .. }
                    if observed.minor == DURABLE_EVENT_SCHEMA_VERSION.minor.saturating_add(1)
            )),
            Tamper::DigestVersion => assert!(matches!(
                error,
                SqliteJournalError::UnsupportedCanonicalDigestInputVersion { observed: 2, .. }
            )),
            Tamper::DifferentEvent | Tamper::MissingTuple | Tamper::PrivateForged => {
                assert!(matches!(error, SqliteJournalError::CorruptDatabase { .. }))
            }
        }
        let raw = Connection::open(&path).unwrap();
        assert_eq!(
            raw.query_row("SELECT COUNT(*) FROM runtime_commands", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            3
        );
        match tamper {
            Tamper::FutureSchema => assert_eq!(
                raw.query_row(
                    "SELECT public_event_schema_minor FROM execution_events WHERE sequence = 1",
                    [],
                    |row| row.get::<_, u16>(0),
                )
                .unwrap(),
                DURABLE_EVENT_SCHEMA_VERSION.minor.saturating_add(1)
            ),
            Tamper::DigestVersion => assert_eq!(
                raw.query_row(
                    "SELECT public_digest_input_version FROM execution_events WHERE sequence = 1",
                    [],
                    |row| row.get::<_, u16>(0),
                )
                .unwrap(),
                2
            ),
            Tamper::DifferentEvent => {
                let first: String = raw
                    .query_row(
                        "SELECT public_event_json FROM execution_events WHERE sequence = 1",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                let second: String = raw
                    .query_row(
                        "SELECT public_event_json FROM execution_events WHERE sequence = 2",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(first, second);
            }
            Tamper::MissingTuple => assert_eq!(
                raw.query_row(
                    "SELECT COUNT(*) FROM execution_events
                     WHERE sequence = 1 AND public_event_schema_major IS NULL
                       AND public_event_schema_minor IS NULL
                       AND public_digest_input_version IS NULL AND public_event_json IS NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
                1
            ),
            Tamper::PrivateForged => assert_eq!(
                raw.query_row(
                    "SELECT COUNT(*) FROM execution_events
                     WHERE sequence = 3 AND public_event_schema_major IS NOT NULL
                       AND public_event_schema_minor IS NOT NULL
                       AND public_digest_input_version IS NOT NULL
                       AND public_event_json IS NOT NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
                1
            ),
        }
    }
}

#[test]
fn recovery_private_codec_reopens_the_complete_runtime_and_ledger() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("runtime.db");
    let session_id = id("roundtrip-session", SessionId::new);
    let attempt_1 = id("roundtrip-runtime-attempt-1", ModelAttemptId::new);
    let attempt_2 = id("roundtrip-runtime-attempt-2", ModelAttemptId::new);
    let tool_call_id = id("roundtrip-call", ToolCallId::new);
    let effect_1 = id("roundtrip-effect-1", EffectId::new);
    let effect_2 = id("roundtrip-effect-2", EffectId::new);
    let assistant_item_id = id("roundtrip-assistant", AssistantItemId::new);
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: vec![
                FixtureProviderEvent::ToolCallStarted {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "read_file".to_owned(),
                },
                FixtureProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    fragment: "{\"path\":\"README.md\"}".to_owned(),
                },
                FixtureProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments: "{\"path\":\"README.md\"}".to_owned(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_1.clone(),
                    assistant_item_ids: Vec::new(),
                    tool_call_ids: vec![tool_call_id.clone()],
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: attempt_1.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: attempt_1.clone(),
                    terminal: ProviderTerminal::completed(),
                },
            ],
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: attempt_2.clone(),
            },
            events: vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: Vec::new(),
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: attempt_2.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: attempt_2,
                    terminal: ProviderTerminal::completed(),
                },
            ],
        },
    ]);
    let mut planner = FakeToolPlanner::ordered(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        vec![
            PlannedEffect::new(effect_1, EffectRecovery::ManualRecovery),
            PlannedEffect::new(effect_2, EffectRecovery::ManualRecovery),
        ],
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, "first return is not durable"),
        FakeEffectStep::returned(EffectOutcome::Applied, "second return is not durable"),
    ]);
    let mut ids = DeterministicIds::new("roundtrip-runtime").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                id("roundtrip-turn", TurnId::new),
                "read README",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    let expected_projection = journal.projection().clone();
    let expected_ledger = journal.ledger().to_vec();
    let expected_records = journal.records().to_vec();
    let expected_last_sequence = journal.last_event_sequence();
    let raw = Connection::open(&path).unwrap();
    let public_current: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM execution_events
             WHERE public_event_schema_major = ?1 AND public_event_schema_minor = ?2
               AND public_digest_input_version = ?3 AND public_event_json IS NOT NULL",
            params![
                DURABLE_EVENT_SCHEMA_VERSION.major,
                DURABLE_EVENT_SCHEMA_VERSION.minor,
                CANONICAL_DIGEST_INPUT_VERSION_V1.0,
            ],
            |row| row.get(0),
        )
        .unwrap();
    let private_only: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM execution_events
             WHERE public_event_schema_major IS NULL
               AND public_event_schema_minor IS NULL
               AND public_digest_input_version IS NULL
               AND public_event_json IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(public_current > 0);
    assert!(private_only > 0);
    drop(raw);
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ProviderTransportEnded { .. }
                ) && record.durable_event_envelope().is_none()
            })
    );
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .any(|record| {
                record
                    .durable_event_envelope()
                    .is_some_and(|envelope| envelope.schema_version == DURABLE_EVENT_SCHEMA_VERSION)
            })
    );
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ModelAttemptTerminalRecorded { .. }
                ) && record.durable_event_envelope().is_none()
            })
    );
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolIntentRecorded { .. }
                ) && record.durable_event_envelope().is_none()
            })
    );
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolAuthorizationResolved { .. }
                ) && record.durable_event_envelope().is_none()
            })
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.projection(), &expected_projection);
    assert_eq!(reopened.ledger(), expected_ledger);
    assert_eq!(reopened.records(), expected_records);
    assert_eq!(reopened.last_event_sequence(), expected_last_sequence);
    assert_eq!(reopened.replay().unwrap().projection, expected_projection);
}

#[test]
fn assistant_continuation_reopens_in_event_and_ledger() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("assistant-continuation.db");
    let session_id = id("assistant-continuation-session", SessionId::new);
    let turn_id = id("assistant-continuation-turn", TurnId::new);
    let attempt_id = id("assistant-continuation-attempt", ModelAttemptId::new);
    let assistant_item_id = id("assistant-continuation-item", AssistantItemId::new);
    let continuation = AssistantContinuation::new("opaque continuation payload".to_owned());
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();

    commit_action(
        &mut journal,
        "assistant-continuation-turn-command",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "continue this".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        &mut journal,
        "assistant-continuation-attempt-command",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );

    let item = CommittedAssistantItem::new(assistant_item_id.clone(), "visible response")
        .unwrap()
        .with_continuation(Some(continuation.clone()));
    commit_action(
        &mut journal,
        "assistant-continuation-item-command",
        ReducerAction::CommitAssistantItem {
            attempt_id: attempt_id.clone(),
            item: item.clone(),
        },
        vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            assistant_item_id,
            text: item.text().to_owned(),
            continuation: item.continuation().cloned(),
        }],
    );

    let expected_records = journal.records().to_vec();
    let expected_ledger = journal.ledger().to_vec();
    let committed_event_item = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .find_map(|record| match record.event() {
            ReducerEvent::AssistantItemCommitted { item, .. } => Some(item.clone()),
            _ => None,
        })
        .expect("committed assistant event");
    assert_eq!(committed_event_item, item);
    assert_eq!(
        expected_ledger.last(),
        Some(&SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id,
            attempt_id,
            assistant_item_id: item.assistant_item_id().clone(),
            text: item.text().to_owned(),
            continuation: item.continuation().cloned(),
        })
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.records(), expected_records);
    assert_eq!(reopened.ledger(), expected_ledger);
    let reopened_event_item = reopened
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .find_map(|record| match record.event() {
            ReducerEvent::AssistantItemCommitted { item, .. } => Some(item),
            _ => None,
        })
        .expect("reopened assistant event");
    assert_eq!(reopened_event_item, &item);
    assert_eq!(reopened_event_item.continuation(), Some(&continuation));
}

#[test]
fn started_hook_effect_recovers_as_unknown_without_retry_or_provider_continuation() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("hook-recovery.db");
    let session_id = id("hook-recovery-session", SessionId::new);
    let turn_id = id("hook-recovery-turn", TurnId::new);
    let source_call_id = id("hook-recovery-source-call", ToolCallId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    let mut ids = DeterministicIds::new("hook-recovery-runtime").unwrap();
    let mut driver = RuntimeDriver::default();
    let mut planner = RecoveryHookPlanner::default();
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "edit applied");

    let start = driver
        .start_turn_step(&mut journal, &mut ids, turn_id, "edit")
        .unwrap();
    let source_attempt_id = match start {
        RuntimeStep::ProviderDispatch { attempt_id, .. } => attempt_id,
        other => panic!("expected Provider dispatch, got {other:?}"),
    };
    let provider_events = vec![
        FixtureProviderEvent::ToolCallStarted {
            attempt_id: source_attempt_id.clone(),
            tool_call_id: source_call_id.clone(),
            name: "workspace.write".to_owned(),
        },
        FixtureProviderEvent::ToolCallFinalized {
            attempt_id: source_attempt_id.clone(),
            tool_call_id: source_call_id.clone(),
            arguments: r#"{"schema_version":1,"path":"answer.py"}"#.to_owned(),
        },
        FixtureProviderEvent::AssistantProposalAccepted {
            attempt_id: source_attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: vec![source_call_id],
        },
        FixtureProviderEvent::TransportEnded {
            attempt_id: source_attempt_id.clone(),
        },
        FixtureProviderEvent::Terminal {
            attempt_id: source_attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ];
    let source_step = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            source_attempt_id.clone(),
            Ok(provider_events),
        )
        .unwrap();
    let RuntimeStep::EffectDispatch(source_dispatch) = source_step else {
        panic!("expected the source edit effect dispatch");
    };
    let source_request = source_dispatch.request();
    let source_tool_call_id = source_request.intent().tool_call_id().clone();
    let source_intent_digest = source_request.intent().digest().clone();
    let source_effect_id = source_request.effect().effect_id().clone();
    let source_completion = executor.execute(*source_dispatch).unwrap();
    let hook_step = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            source_attempt_id.clone(),
            source_tool_call_id,
            source_intent_digest,
            source_effect_id,
            Ok(source_completion),
            Ok(None),
        )
        .unwrap();
    let RuntimeStep::EffectDispatch(hook_dispatch) = hook_step else {
        panic!("expected the Hook effect dispatch");
    };
    assert_eq!(planner.after_batch_calls, 1);
    let hook_request = hook_dispatch.request();
    assert_eq!(
        hook_request.intent().principal().kind(),
        ToolPrincipalKind::Hook
    );
    let hook_call_id = hook_request.intent().tool_call_id().clone();
    let hook_effect_id = hook_request.effect().effect_id().clone();
    let hook_call = journal
        .projection()
        .current_attempt()
        .unwrap()
        .tool_calls()
        .iter()
        .find(|call| call.tool_call_id() == &hook_call_id)
        .expect("the scheduled Hook call");
    assert_eq!(hook_call.effects()[0].phase(), ToolEffectPhase::Started);
    drop(hook_dispatch);
    assert_eq!(executor.call_count(), 1, "the Hook must still be in flight");
    let hook_event_count = |journal: &SqliteRuntimeJournal| {
        journal
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::HookIntentRecorded { .. }
                )
            })
            .count()
    };
    assert_eq!(hook_event_count(&journal), 1);
    assert_eq!(
        journal
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .len(),
        1
    );
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(hook_event_count(&reopened), 1);
    let mut provider = FixtureProvider::new(Vec::new());
    let mut recovery_planner = RecoveryHookPlanner::default();
    let mut recovery_authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut recovery_approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut recovery_executor = FakeEffectExecutor::scripted(Vec::new());
    let mut recovery_ids = DeterministicIds::new("hook-recovery-reopen").unwrap();
    let progress = RuntimeDriver::default()
        .recover_turn_until_blocked(
            &mut reopened,
            &mut provider,
            &mut recovery_planner,
            &mut recovery_authorizer,
            &mut recovery_approval,
            &mut recovery_executor,
            &mut recovery_ids,
        )
        .unwrap();
    assert_eq!(
        progress,
        RuntimeProgress::Terminal(TurnTerminalState::RecoveryRequired)
    );
    assert_eq!(recovery_planner.after_batch_calls, 0);
    assert_eq!(recovery_executor.call_count(), 0);
    assert!(provider.transcript().is_empty());
    assert_eq!(hook_event_count(&reopened), 1);
    assert_eq!(
        reopened
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .len(),
        1
    );
    let hook_call = reopened
        .projection()
        .current_attempt()
        .unwrap()
        .tool_calls()
        .iter()
        .find(|call| call.tool_call_id() == &hook_call_id)
        .expect("the persisted Hook call");
    assert_eq!(hook_call.effects()[0].effect_id(), &hook_effect_id);
    assert_eq!(
        hook_call.effects()[0].phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::OutcomeUnknown)
    );
    assert!(matches!(
        hook_call.committed_outcome(),
        Some(CanonicalToolOutcome::Effect(effect))
            if effect.outcome == EffectOutcome::OutcomeUnknown
    ));
    assert_eq!(
        reopened.replay().unwrap().projection,
        *reopened.projection()
    );
}

#[test]
fn interrupt_request_is_a_replayable_private_fact_after_process_reopen() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("interrupt.db");
    let session_id = id("interrupt-session", SessionId::new);
    let mut provider = FixtureProvider::new(Vec::new()).with_cancellation_outcome(
        codepursuit_core::ProviderCancellationOutcome::ProviderConfirmedCancelled,
    );
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut ids = DeterministicIds::new("interrupt-runtime").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    RuntimeDriver::default()
        .start_turn_step(
            &mut journal,
            &mut ids,
            id("interrupt-turn", TurnId::new),
            "interrupt me",
        )
        .unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut ids)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .any(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::TurnInterruptRequested
                ) && record.durable_event_envelope().is_none()
            })
    );
    let expected = journal.projection().clone();
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&path, session_id).unwrap();
    assert_eq!(reopened.projection(), &expected);
    assert_eq!(
        reopened.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Interrupted)
    );
}

#[test]
fn research_reader_queries_use_bounded_indexes_on_new_database() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("research-query-plan.db");
    let session_id = id("research-query-plan", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    commit_completed_exchange(&mut journal, "query-plan-seed");
    let connection = Connection::open(&path).unwrap();
    let plans = [
        (
            "EXPLAIN QUERY PLAN SELECT sequence, turn_id, payload_json FROM execution_events
          WHERE session_id = ?1 AND json_extract(payload_json, '$.payload.attempt_id') IS NOT NULL
            AND json_extract(payload_json, '$.payload.attempt_id') = ?2 ORDER BY sequence",
            "execution_events_by_attempt",
            "<expr>=?",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT sequence, turn_id, payload_json FROM execution_events
          WHERE session_id = ?1 AND command_id = ?2 ORDER BY ordinal LIMIT 1",
            "sqlite_autoindex_execution_events_",
            "command_id=?",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT turn_id, payload_json FROM execution_events
          WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence",
            "sqlite_autoindex_execution_events_",
            "sequence>?",
        ),
    ];
    for (sql, index, condition) in plans {
        let mut statement = connection.prepare(sql).unwrap();
        let detail: Vec<String> = statement
            .query_map(params![session_id.as_str(), "1"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let plan = detail.join("; ");
        assert!(
            plan.contains("SEARCH execution_events")
                && plan.contains(index)
                && plan.contains(condition),
            "{plan}"
        );
        assert!(
            !plan.contains("SCAN") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }
}

#[test]
fn research_attempt_index_is_canonical_in_open_and_backup_and_schema_28_is_preserved() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("schema-29.db");
    let backup = directory.path().join("schema-29-backup.db");
    let cas_root = directory.path().join("schema-29.cas");
    let session_id = id("schema-29-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
    journal
        .bind_session_descriptor(&session_descriptor())
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    commit_completed_exchange(&mut journal, "schema-29-fixture");
    drop(journal);
    backup_database(&path, &backup).unwrap();
    validate_database_backup(&backup, &cas_root).unwrap();
    SqliteRuntimeJournal::open_read_only(&backup, session_id.clone()).unwrap();
    let original_sql: String = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'execution_events_by_attempt'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let backup_sql: String = Connection::open(&backup)
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'execution_events_by_attempt'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_sql, backup_sql);

    for (label, ddl) in [
        ("missing", "DROP INDEX execution_events_by_attempt;"),
        (
            "changed",
            "DROP INDEX execution_events_by_attempt; CREATE INDEX execution_events_by_attempt ON execution_events(session_id, sequence);",
        ),
    ] {
        let damaged = directory.path().join(format!("schema-29-{label}.db"));
        backup_database(&path, &damaged).unwrap();
        Connection::open(&damaged)
            .unwrap()
            .execute_batch(ddl)
            .unwrap();
        for result in [
            SqliteRuntimeJournal::open(&damaged, session_id.clone()),
            SqliteRuntimeJournal::open_read_only(&damaged, session_id.clone()),
        ] {
            assert!(
                matches!(result, Err(SqliteJournalError::CorruptDatabase { detail }) if detail.contains("attempt index"))
            );
        }
        assert!(matches!(validate_database_backup(&damaged, &cas_root),
            Err(SqliteJournalError::CorruptDatabase { detail }) if detail.contains("attempt index")));
    }

    let old = directory.path().join("schema-28.db");
    backup_database(&path, &old).unwrap();
    let raw = Connection::open(&old).unwrap();
    raw.execute_batch("DROP INDEX execution_events_by_attempt; PRAGMA user_version = 28;")
        .unwrap();
    drop(raw);
    let original_bytes = std::fs::read(&old).unwrap();
    for result in [
        SqliteRuntimeJournal::open(&old, session_id.clone()),
        SqliteRuntimeJournal::open_read_only(&old, session_id.clone()),
    ] {
        assert!(matches!(
            result,
            Err(SqliteJournalError::UnsupportedDatabaseSchema {
                observed: 28,
                supported: DATABASE_SCHEMA_VERSION
            })
        ));
    }
    assert!(matches!(
        validate_database_backup(&old, &cas_root),
        Err(SqliteJournalError::UnsupportedDatabaseSchema {
            observed: 28,
            supported: DATABASE_SCHEMA_VERSION
        })
    ));
    assert_eq!(std::fs::read(&old).unwrap(), original_bytes);
}
