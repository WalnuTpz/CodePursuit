use super::research_result::{
    decode_research_event, open_research_database, read_child_descriptor, read_child_start_sequence,
};
use super::*;
use codepursuit_core::ReducerEvent;

// Both tables have an existing (session_id, command_id, ordinal) index.
const GUIDANCE_EVENTS_SQL: &str = "SELECT sequence, turn_id, payload_json FROM execution_events
    WHERE session_id = ?1 AND command_id = ?2
      AND json_extract(payload_json, '$.kind') IN ('TurnInputAccepted', 'ModelAttemptStarted')
    ORDER BY ordinal";
const GUIDANCE_LEDGER_SQL: &str = "SELECT payload_json FROM semantic_ledger
    WHERE session_id = ?1 AND command_id = ?2
      AND json_extract(payload_json, '$.kind') = 'UserInputAccepted'
    ORDER BY ordinal";

#[derive(Debug, Clone)]
pub struct CodingGuidanceReadRequest<'a> {
    pub child_session_id: &'a SessionId,
    pub start_command_id: &'a CommandId,
    pub child_turn_id: &'a TurnId,
    pub start_sequence: EventSequence,
    pub guidance_command_id: &'a CommandId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingGuidanceAcceptance {
    /// Sequence of the original TurnInputAccepted event.
    pub accepted_sequence: EventSequence,
    pub attempt_id: ModelAttemptId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingGuidanceObservation {
    pub descriptor: SessionDescriptor,
    pub observed_sequence: EventSequence,
    pub acceptance: Option<CodingGuidanceAcceptance>,
}

fn invocation_unavailable(detail: &str) -> SqliteJournalError {
    SqliteJournalError::CodingInvocationUnavailable {
        detail: detail.to_owned(),
    }
}

/// Read one guidance command inside an already-authorized coding invocation.
///
/// The caller resolves the original parent task and supplies its confirmed
/// start, then validates the returned child descriptor against that task's
/// parent and root. The read transaction fixes its own current observation
/// bound, including while the original Turn is running. No acceptance means no durable proof;
/// it does not distinguish queued guidance from guidance that was never sent.
pub fn read_coding_guidance(
    child_db: impl AsRef<Path>,
    request: CodingGuidanceReadRequest<'_>,
) -> Result<CodingGuidanceObservation, SqliteJournalError> {
    let mut connection = open_research_database(child_db.as_ref())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&transaction)?;
    let descriptor = read_child_descriptor(&transaction, request.child_session_id)?;
    let start = read_child_start_sequence(
        &transaction,
        request.child_session_id,
        request.start_command_id,
        request.child_turn_id,
        invocation_unavailable,
    )?;
    if request.start_sequence.0 != from_sqlite_u64(start, "coding invocation start")? {
        return Err(invocation_unavailable(
            "task start does not match its child Turn",
        ));
    }
    let (_, observed_sequence) = projection_cursor(&transaction, request.child_session_id)?;
    let end = to_sqlite_u64(observed_sequence.0, "coding guidance observation sequence")?;

    let mut accepted_sequence = None;
    let mut started_attempt = None;
    {
        let mut statement = transaction
            .prepare(GUIDANCE_EVENTS_SQL)
            .map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![
                request.child_session_id.as_str(),
                request.guidance_command_id.as_str(),
            ])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let sequence: i64 = row.get(0).map_err(map_sqlite)?;
            let turn: String = row.get(1).map_err(map_sqlite)?;
            if sequence <= start || sequence > end || turn != request.child_turn_id.as_str() {
                continue;
            }
            let payload: String = row.get(2).map_err(map_sqlite)?;
            match decode_research_event(&payload)? {
                ReducerEvent::TurnInputAccepted { turn_id }
                    if &turn_id == request.child_turn_id =>
                {
                    accepted_sequence = Some(sequence);
                }
                ReducerEvent::ModelAttemptStarted { attempt_id } if accepted_sequence.is_some() => {
                    started_attempt = Some(attempt_id);
                    break;
                }
                _ => {}
            }
        }
    }

    let acceptance = if let (Some(sequence), Some(attempt_id)) =
        (accepted_sequence, started_attempt)
    {
        let mut statement = transaction
            .prepare(GUIDANCE_LEDGER_SQL)
            .map_err(map_sqlite)?;
        let mut rows = statement
            .query(params![
                request.child_session_id.as_str(),
                request.guidance_command_id.as_str(),
            ])
            .map_err(map_sqlite)?;
        let mut accepted_input = false;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let payload: String = row.get(0).map_err(map_sqlite)?;
            let entry = decode_ledger(&payload, &ProposalMap::default()).map_err(|error| {
                SqliteJournalError::Codec {
                    detail: error.to_string(),
                }
            })?;
            if matches!(entry, SemanticLedgerEntry::UserInputAccepted {
                turn_id, source: TurnInputSource::User, ..
            } if &turn_id == request.child_turn_id)
            {
                accepted_input = true;
                break;
            }
        }
        if accepted_input {
            Some(CodingGuidanceAcceptance {
                accepted_sequence: EventSequence(from_sqlite_u64(sequence, "guidance acceptance")?),
                attempt_id,
            })
        } else {
            None
        }
    } else {
        None
    };

    transaction.commit().map_err(map_sqlite)?;
    Ok(CodingGuidanceObservation {
        descriptor,
        observed_sequence,
        acceptance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, CommittedAssistantItem, ProviderApiSurfaceV1, ProviderEndpointV1,
        ProviderKind, ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint,
    };
    use codepursuit_protocol::AssistantItemId;
    use tempfile::TempDir;

    fn descriptor() -> SessionDescriptor {
        SessionDescriptor::new(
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
        .unwrap()
    }

    fn apply(
        journal: &mut SqliteRuntimeJournal,
        command: CommandId,
        action: ReducerAction,
        ledger: Vec<SemanticLedgerEntry>,
    ) -> EventSequence {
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
            .commit(command, revision, reduction, ledger)
            .unwrap();
        journal.last_event_sequence()
    }

    fn start(journal: &mut SqliteRuntimeJournal, name: &str) -> (TurnId, CommandId, EventSequence) {
        let turn = TurnId::new(format!("turn-{name}")).unwrap();
        let command = CommandId::new(format!("start-{name}")).unwrap();
        let sequence = apply(
            journal,
            command.clone(),
            ReducerAction::StartTurn {
                turn_id: turn.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn.clone(),
                source: TurnInputSource::User,
                input: "original task".to_owned(),
                attachments: Vec::new(),
            }],
        );
        (turn, command, sequence)
    }

    fn accept(
        journal: &mut SqliteRuntimeJournal,
        turn: &TurnId,
        command: &CommandId,
        attempt: &ModelAttemptId,
    ) -> (EventSequence, EventSequence) {
        let before = journal.last_event_sequence();
        let end = apply(
            journal,
            command.clone(),
            ReducerAction::AcceptTurnInputAndStartModelAttempt {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn.clone(),
                source: TurnInputSource::User,
                input: "continue with this guidance".to_owned(),
                attachments: Vec::new(),
            }],
        );
        let acceptance = EventSequence(before.0 + 1);
        assert_eq!(end.0, acceptance.0 + 1);
        (acceptance, end)
    }

    fn finish_provider_attempt(
        journal: &mut SqliteRuntimeJournal,
        turn: &TurnId,
        attempt: &ModelAttemptId,
        name: &str,
    ) {
        let item = AssistantItemId::new(format!("answer-{name}")).unwrap();
        apply(
            journal,
            CommandId::new(format!("provider-result-{name}")).unwrap(),
            ReducerAction::RecordProviderBatch {
                attempt_id: attempt.clone(),
                continuation_offer: None,
                observation: None,
                assistant_items: vec![CommittedAssistantItem::new(item.clone(), "answer").unwrap()],
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
            },
            vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                assistant_item_id: item,
                text: "answer".to_owned(),
                continuation: None,
            }],
        );
    }

    fn initial_attempt(journal: &mut SqliteRuntimeJournal, turn: &TurnId, name: &str) -> CommandId {
        let attempt = ModelAttemptId::new(format!("initial-attempt-{name}")).unwrap();
        let command = CommandId::new(format!("initial-command-{name}")).unwrap();
        apply(
            journal,
            command.clone(),
            ReducerAction::StartModelAttempt {
                attempt_id: attempt.clone(),
            },
            Vec::new(),
        );
        finish_provider_attempt(journal, turn, &attempt, name);
        command
    }

    fn observe(
        database: &Path,
        session: &SessionId,
        start_command: &CommandId,
        turn: &TurnId,
        start_sequence: EventSequence,
        steer_command: &CommandId,
    ) -> Result<CodingGuidanceObservation, SqliteJournalError> {
        read_coding_guidance(
            database,
            CodingGuidanceReadRequest {
                child_session_id: session,
                start_command_id: start_command,
                child_turn_id: turn,
                start_sequence,
                guidance_command_id: steer_command,
            },
        )
    }

    #[test]
    fn guidance_is_scoped_to_the_original_task_command_at_the_current_snapshot() {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("child.db");
        let session = SessionId::new("coding-guidance-child").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
        let descriptor = descriptor();
        journal.bind_session_descriptor(&descriptor).unwrap();
        let (turn, start_command, start_sequence) = start(&mut journal, "original");
        let initial_command = initial_attempt(&mut journal, &turn, "original");
        let steer = CommandId::new("steer-original").unwrap();
        let before = observe(
            &database,
            &session,
            &start_command,
            &turn,
            start_sequence,
            &steer,
        )
        .unwrap();
        assert_eq!(before.observed_sequence, journal.last_event_sequence());
        assert_eq!(before.acceptance, None);
        let attempt = ModelAttemptId::new("attempt-original-guidance").unwrap();
        let (sequence, end) = accept(&mut journal, &turn, &steer, &attempt);
        let expected = Some(CodingGuidanceAcceptance {
            accepted_sequence: sequence,
            attempt_id: attempt.clone(),
        });
        let observation = observe(
            &database,
            &session,
            &start_command,
            &turn,
            start_sequence,
            &steer,
        )
        .unwrap();
        assert_eq!(observation.descriptor, descriptor);
        assert_eq!(observation.observed_sequence, end);
        assert_eq!(observation.acceptance, expected);
        let missing = CommandId::new("steer-never-recorded").unwrap();
        for command in [&missing, &start_command, &initial_command] {
            assert_eq!(
                observe(
                    &database,
                    &session,
                    &start_command,
                    &turn,
                    start_sequence,
                    command
                )
                .unwrap()
                .acceptance,
                None
            );
        }
        assert!(
            observe(
                &database,
                &session,
                &start_command,
                &turn,
                EventSequence(start_sequence.0 + 1),
                &steer
            )
            .is_err()
        );

        finish_provider_attempt(&mut journal, &turn, &attempt, "original-guidance");
        apply(
            &mut journal,
            CommandId::new("begin-commit-original").unwrap(),
            ReducerAction::BeginTurnCommit,
            Vec::new(),
        );
        apply(
            &mut journal,
            CommandId::new("commit-original").unwrap(),
            ReducerAction::CommitTurn,
            Vec::new(),
        );
        let (later_turn, later_start, later_sequence) = start(&mut journal, "later-task");
        initial_attempt(&mut journal, &later_turn, "later-task");
        let later_steer = CommandId::new("steer-later-task").unwrap();
        let later_attempt = ModelAttemptId::new("attempt-later-guidance").unwrap();
        let (later_acceptance, later_end) =
            accept(&mut journal, &later_turn, &later_steer, &later_attempt);
        assert_eq!(
            observe(
                &database,
                &session,
                &start_command,
                &turn,
                start_sequence,
                &later_steer
            )
            .unwrap()
            .acceptance,
            None
        );
        let original = observe(
            &database,
            &session,
            &start_command,
            &turn,
            start_sequence,
            &steer,
        )
        .unwrap();
        assert_eq!(original.acceptance, expected);
        assert_eq!(original.observed_sequence, later_end);
        assert_eq!(
            observe(
                &database,
                &session,
                &later_start,
                &later_turn,
                later_sequence,
                &later_steer
            )
            .unwrap()
            .acceptance,
            Some(CodingGuidanceAcceptance {
                accepted_sequence: later_acceptance,
                attempt_id: later_attempt
            })
        );
        assert!(
            observe(
                &database,
                &session,
                &start_command,
                &later_turn,
                start_sequence,
                &steer
            )
            .is_err()
        );

        let other_session = SessionId::new("other-coding-child").unwrap();
        let mut other =
            SqliteRuntimeJournal::create_in_database(&database, other_session.clone()).unwrap();
        other.bind_session_descriptor(&descriptor).unwrap();
        let (other_turn, other_start, other_sequence) = start(&mut other, "original");
        initial_attempt(&mut other, &other_turn, "original");
        let other_steer = CommandId::new("steer-other-child").unwrap();
        let other_attempt = ModelAttemptId::new("attempt-other-guidance").unwrap();
        let (other_acceptance, _) = accept(&mut other, &other_turn, &other_steer, &other_attempt);
        assert_eq!(
            observe(
                &database,
                &other_session,
                &other_start,
                &other_turn,
                other_sequence,
                &other_steer
            )
            .unwrap()
            .acceptance,
            Some(CodingGuidanceAcceptance {
                accepted_sequence: other_acceptance,
                attempt_id: other_attempt
            })
        );
        assert_eq!(
            observe(
                &database,
                &session,
                &start_command,
                &turn,
                start_sequence,
                &other_steer
            )
            .unwrap()
            .acceptance,
            None
        );
        drop(other);
        drop(journal);
        assert_eq!(
            observe(
                &database,
                &session,
                &start_command,
                &turn,
                start_sequence,
                &steer
            )
            .unwrap()
            .acceptance,
            expected
        );
    }

    #[test]
    fn guidance_queries_use_the_existing_command_indexes() {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("indexes.db");
        let journal =
            SqliteRuntimeJournal::create(&database, SessionId::new("indexes").unwrap()).unwrap();
        let connection = Connection::open(&database).unwrap();
        drop(journal);
        fn plan<P: rusqlite::Params>(connection: &Connection, sql: &str, args: P) -> String {
            connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(args, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("; ")
        }
        for actual in [
            plan(
                &connection,
                GUIDANCE_EVENTS_SQL,
                params!["session", "command"],
            ),
            plan(
                &connection,
                GUIDANCE_LEDGER_SQL,
                params!["session", "command"],
            ),
        ] {
            assert!(actual.contains("command_id=?"), "{actual}");
            assert!(
                !actual.contains("SCAN") && !actual.contains("TEMP B-TREE"),
                "{actual}"
            );
        }
    }
}
