use codepursuit_core::{
    AccountProfileIdentity, ObservedAssistantItem, PlatformFileIdentityV1, ProviderApiSurfaceV1,
    ProviderEndpointV1, ProviderKind, ProviderModelIdentity, ProviderOutputObservation,
    ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint, ReducerAction,
    ReducerCommand, SemanticLedgerEntry, TurnInputSource, WorkspaceRootBindingV1, reduce,
};
use codepursuit_protocol::{
    AssistantItemId, CommandId, ModelAttemptId, SessionId, TurnId, WorkspaceId,
};
use codepursuit_storage::{
    SessionDescriptor, SqliteJournalError, SqliteRuntimeJournal, backup_database,
    validate_database_backup,
};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

struct Fixture {
    directory: TempDir,
    database: PathBuf,
    cas: PathBuf,
    session: SessionId,
    journal: SqliteRuntimeJournal,
}

impl Fixture {
    fn new() -> Self {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("provider-output.db");
        let cas = directory.path().join("cas");
        let session = SessionId::new("provider-output-parent").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
        journal.bind_cas_root(&cas).unwrap();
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
        journal
            .bind_workspace_root(&WorkspaceRootBindingV1::new(
                WorkspaceId::new("provider-output-workspace").unwrap(),
                PlatformFileIdentityV1::new(vec![9, 4, 1]).unwrap(),
            ))
            .unwrap();
        Self {
            directory,
            database,
            cas,
            session,
            journal,
        }
    }
}

fn apply(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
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
        .commit(
            CommandId::new(command).unwrap(),
            revision,
            reduction,
            ledger,
        )
        .unwrap();
}

fn start_attempt(journal: &mut SqliteRuntimeJournal, label: &str) -> (TurnId, ModelAttemptId) {
    let turn = TurnId::new(format!("turn-{label}")).unwrap();
    let attempt = ModelAttemptId::new(format!("attempt-{label}")).unwrap();
    apply(
        journal,
        &format!("start-{label}"),
        ReducerAction::StartTurn {
            turn_id: turn.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn.clone(),
            source: TurnInputSource::User,
            input: format!("request {label}"),
            attachments: Vec::new(),
        }],
    );
    apply(
        journal,
        &format!("attempt-{label}"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt.clone(),
        },
        Vec::new(),
    );
    (turn, attempt)
}

fn observation(
    item: &AssistantItemId,
    text: &str,
    observed_bytes: usize,
) -> ProviderOutputObservation {
    ProviderOutputObservation::new(
        vec![ObservedAssistantItem::new(item.clone(), text, observed_bytes).unwrap()],
        1,
        5,
    )
    .unwrap()
}

fn batch(attempt: &ModelAttemptId, observation: ProviderOutputObservation) -> ReducerAction {
    ReducerAction::RecordProviderBatch {
        attempt_id: attempt.clone(),
        observation: Some(observation),
        continuation_offer: None,
        assistant_items: Vec::new(),
        proposals: Vec::new(),
        usage: Vec::new(),
        diagnostics: Vec::new(),
        terminal: ProviderTerminal::abnormal_eof(),
    }
}

fn append_partial(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    text: &str,
    observed_bytes: usize,
) -> (TurnId, ModelAttemptId, AssistantItemId) {
    let (turn, attempt) = start_attempt(journal, label);
    let item = AssistantItemId::new("shared-item").unwrap();
    let observation = observation(&item, text, observed_bytes);
    apply(
        journal,
        &format!("batch-{label}"),
        batch(&attempt, observation.clone()),
        vec![SemanticLedgerEntry::ProviderOutputObserved {
            turn_id: turn.clone(),
            attempt_id: attempt.clone(),
            observation: observation.metadata(),
        }],
    );
    apply(
        journal,
        &format!("fail-{label}"),
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    (turn, attempt, item)
}

#[test]
fn provider_output_reopens_with_original_terminal_and_utf8_pages() {
    let mut fixture = Fixture::new();
    let text = "A雪🙂Z";
    let first = append_partial(&mut fixture.journal, "first", text, text.len() + 3);
    let second = append_partial(&mut fixture.journal, "second", "later", 5);
    let store = fixture.journal.tool_output_store(&fixture.cas).unwrap();
    let record = store.provider_output_record(&first.1, &first.2).unwrap();
    assert_eq!(record.source_session_id, fixture.session);
    assert_eq!(record.turn_id, first.0);
    assert_eq!(record.attempt_id, first.1);
    assert_eq!(record.assistant_item_id, first.2);
    assert_eq!(record.terminal, ProviderTerminal::abnormal_eof());
    assert_eq!(record.text, text);
    assert_eq!(
        (
            record.observed_bytes,
            record.retained_bytes,
            record.truncated
        ),
        (12, 9, true)
    );
    assert!(!format!("{record:?}").contains(text));
    let page = store
        .read_provider_output(&first.1, &first.2, 0, 4)
        .unwrap();
    assert_eq!(page.text, "A雪");
    assert_eq!(page.next_offset, Some(4));
    assert!(!format!("{page:?}").contains("A雪"));
    let page = store
        .read_provider_output(&first.1, &first.2, 4, 4)
        .unwrap();
    assert_eq!(page.text, "🙂");
    assert_eq!(page.next_offset, Some(8));
    assert_eq!(
        store
            .read_provider_output(&first.1, &first.2, 9, 4)
            .unwrap()
            .next_offset,
        None
    );
    assert!(matches!(
        store.read_provider_output(&first.1, &first.2, 2, 4),
        Err(SqliteJournalError::ProviderOutputInvalidByteOffset { offset: 2 })
    ));
    assert!(matches!(
        store.read_provider_output(&first.1, &first.2, 10, 4),
        Err(SqliteJournalError::ProviderOutputRangeOutOfBounds { .. })
    ));
    for size in [0, 3, 8193] {
        assert!(matches!(
            store.read_provider_output(&first.1, &first.2, 0, size),
            Err(SqliteJournalError::ProviderOutputPageSizeInvalid { .. })
        ));
    }
    assert_eq!(
        store
            .read_provider_output(&first.1, &first.2, 0, 8192)
            .unwrap()
            .text,
        text
    );
    assert_eq!(
        store
            .provider_output_record(&second.1, &second.2)
            .unwrap()
            .text,
        "later"
    );
    let sibling = SqliteRuntimeJournal::create_in_database(
        &fixture.database,
        SessionId::new("provider-output-unrelated").unwrap(),
    )
    .unwrap();
    assert!(matches!(
        sibling
            .tool_output_store(&fixture.cas)
            .unwrap()
            .provider_output_record(&first.1, &first.2),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));
    drop(sibling);
    let missing = AssistantItemId::new("omitted-item").unwrap();
    let error = store
        .provider_output_record(&first.1, &missing)
        .unwrap_err()
        .to_string();
    assert!(error.contains("no retained item"));
    assert_eq!(error.matches("provider output unavailable").count(), 1);

    let raw = Connection::open(&fixture.database).unwrap();
    let (private_json, public_json, command): (String, Option<String>, String) = raw
        .query_row(
            "SELECT payload_json, public_event_json, command_id FROM execution_events
         WHERE session_id = ?1 AND json_extract(payload_json, '$.kind') = 'ProviderOutputObserved'
         AND json_extract(payload_json, '$.payload.attempt_id') = ?2",
            (fixture.session.as_str(), first.1.as_str()),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(private_json.contains(text));
    assert!(public_json.is_none());
    let ledger_json: String = raw
        .query_row(
            "SELECT payload_json FROM semantic_ledger WHERE session_id = ?1 AND command_id = ?2",
            (fixture.session.as_str(), command.as_str()),
            |row| row.get(0),
        )
        .unwrap();
    assert!(!ledger_json.contains(text));
    let terminal_command: String = raw
        .query_row(
            "SELECT command_id FROM execution_events WHERE session_id = ?1
         AND json_extract(payload_json, '$.kind') = 'ProviderTerminalDetailRecorded'
         AND json_extract(payload_json, '$.payload.attempt_id') = ?2",
            (fixture.session.as_str(), first.1.as_str()),
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(terminal_command, command);
    drop(raw);
    drop(fixture.journal);
    let reopened = SqliteRuntimeJournal::open(&fixture.database, fixture.session.clone()).unwrap();
    assert_eq!(
        reopened
            .tool_output_store(&fixture.cas)
            .unwrap()
            .provider_output_record(&first.1, &first.2)
            .unwrap(),
        record
    );
}

#[test]
fn provider_output_backup_and_shortened_refork_preserve_only_inherited_sources() {
    let mut fixture = Fixture::new();
    let first = append_partial(&mut fixture.journal, "one", "first", 5);
    let second = append_partial(&mut fixture.journal, "two", "second", 6);
    let child_id = SessionId::new("provider-output-full-child").unwrap();
    fixture
        .journal
        .fork_current(child_id.clone(), fixture.journal.projection().revision())
        .unwrap();
    let mut child = SqliteRuntimeJournal::open(&fixture.database, child_id).unwrap();
    let full = child.tool_output_store(&fixture.cas).unwrap();
    let later = append_partial(&mut fixture.journal, "later", "after fork", 10);
    assert_eq!(
        full.provider_output_record(&first.1, &first.2)
            .unwrap()
            .text,
        "first"
    );
    assert_eq!(
        full.provider_output_record(&second.1, &second.2)
            .unwrap()
            .text,
        "second"
    );
    assert!(matches!(
        full.provider_output_record(&later.1, &later.2),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));

    let prefix_id = SessionId::new("provider-output-prefix-child").unwrap();
    let before_second = child.fork_requests()[1].clone();
    child
        .fork_before_request(prefix_id.clone(), &before_second)
        .unwrap();
    drop(child);
    let prefix = SqliteRuntimeJournal::open(&fixture.database, prefix_id.clone()).unwrap();
    let inherited = prefix.tool_output_store(&fixture.cas).unwrap();
    let record = inherited
        .provider_output_record(&first.1, &first.2)
        .unwrap();
    assert_eq!(record.source_session_id, fixture.session);
    for source in [&second, &later] {
        assert!(matches!(
            inherited.provider_output_record(&source.1, &source.2),
            Err(SqliteJournalError::ProviderOutputUnavailable { .. })
        ));
    }
    drop(prefix);

    let backup = fixture.directory.path().join("backup.db");
    backup_database(&fixture.database, &backup).unwrap();
    validate_database_backup(&backup, &fixture.cas).unwrap();
    let restored = SqliteRuntimeJournal::open(&backup, prefix_id.clone()).unwrap();
    let restored_store = restored.tool_output_store(&fixture.cas).unwrap();
    assert_eq!(
        restored_store
            .provider_output_record(&first.1, &first.2)
            .unwrap(),
        record
    );
    assert!(matches!(
        restored_store.provider_output_record(&second.1, &second.2),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));
    drop(restored);

    let scope = SqliteRuntimeJournal::delete_scope(&fixture.database, &prefix_id).unwrap();
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &fixture.database,
        &prefix_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    assert!(matches!(
        inherited.provider_output_record(&first.1, &first.2),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));
    assert_eq!(
        full.provider_output_record(&first.1, &first.2)
            .unwrap()
            .text,
        "first"
    );
    SqliteRuntimeJournal::retry_session_delete_cas(
        &fixture.database,
        &fixture.cas,
        &pending.operation_id,
    )
    .unwrap();
    SqliteRuntimeJournal::finish_pending_session_delete(&fixture.database, &pending.operation_id)
        .unwrap();
}

#[test]
fn provider_output_failed_ledger_insert_rolls_back_event_and_terminal() {
    let mut fixture = Fixture::new();
    let (turn, attempt) = start_attempt(&mut fixture.journal, "failed-save");
    let item = AssistantItemId::new("failed-item").unwrap();
    let observation = observation(&item, "observed", 8);
    let store = fixture.journal.tool_output_store(&fixture.cas).unwrap();
    let raw = Connection::open(&fixture.database).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_provider_observation BEFORE INSERT ON semantic_ledger
        WHEN json_extract(NEW.payload_json, '$.kind') = 'ProviderOutputObserved'
        BEGIN SELECT RAISE(ABORT, 'injected observation failure'); END;",
    )
    .unwrap();
    drop(raw);
    let revision = fixture.journal.projection().revision();
    let sequence = fixture.journal.last_event_sequence();
    let reduction = reduce(
        fixture.journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: batch(&attempt, observation.clone()),
        },
    )
    .unwrap();
    let result = fixture.journal.commit(
        CommandId::new("failed-batch").unwrap(),
        revision,
        reduction,
        vec![SemanticLedgerEntry::ProviderOutputObserved {
            turn_id: turn,
            attempt_id: attempt.clone(),
            observation: observation.metadata(),
        }],
    );
    assert!(result.is_err());
    assert_eq!(fixture.journal.projection().revision(), revision);
    assert_eq!(fixture.journal.last_event_sequence(), sequence);
    assert!(matches!(
        store.provider_output_record(&attempt, &item),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));
    drop(fixture.journal);
    let reopened = SqliteRuntimeJournal::open(&fixture.database, fixture.session).unwrap();
    assert_eq!(reopened.last_event_sequence(), sequence);
    assert!(
        !reopened
            .ledger()
            .iter()
            .any(|entry| matches!(entry, SemanticLedgerEntry::ProviderOutputObserved { .. }))
    );
    assert!(matches!(
        reopened
            .tool_output_store(&fixture.cas)
            .unwrap()
            .provider_output_record(&attempt, &item),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));
}

#[test]
fn provider_output_requires_the_original_terminal() {
    let mut fixture = Fixture::new();
    let source = append_partial(&mut fixture.journal, "missing-terminal", "partial", 7);
    let store = fixture.journal.tool_output_store(&fixture.cas).unwrap();
    drop(fixture.journal);
    remove_terminal(&fixture.database, &source.1);
    let error = store
        .provider_output_record(&source.1, &source.2)
        .unwrap_err()
        .to_string();
    assert!(error.contains("original observation has no matching terminal"));
    assert_eq!(error.matches("provider output unavailable").count(), 1);
}

#[test]
fn provider_output_requires_the_original_event() {
    let mut fixture = Fixture::new();
    let source = append_partial(&mut fixture.journal, "missing-event", "partial", 7);
    let store = fixture.journal.tool_output_store(&fixture.cas).unwrap();
    drop(fixture.journal);
    let raw = Connection::open(&fixture.database).unwrap();
    assert_eq!(raw.execute(
        "DELETE FROM execution_events WHERE json_extract(payload_json, '$.kind') = 'ProviderOutputObserved'
         AND json_extract(payload_json, '$.payload.attempt_id') = ?1",
        [source.1.as_str()],
    ).unwrap(), 1);
    drop(raw);
    assert!(matches!(
        store.provider_output_record(&source.1, &source.2),
        Err(SqliteJournalError::ProviderOutputUnavailable { .. })
    ));
}

fn remove_terminal(database: &Path, attempt: &ModelAttemptId) {
    let raw = Connection::open(database).unwrap();
    assert_eq!(raw.execute(
        "DELETE FROM execution_events WHERE json_extract(payload_json, '$.kind') = 'ProviderTerminalDetailRecorded'
         AND json_extract(payload_json, '$.payload.attempt_id') = ?1",
        [attempt.as_str()],
    ).unwrap(), 1);
}
