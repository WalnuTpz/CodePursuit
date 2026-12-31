use codepursuit_core::{
    CommittedAssistantItem, ExecutionEventRecord, ExecutionTransaction, JournalCommit,
    ModelAttemptOutcome, ProviderTerminal, ReducerAction, ReducerCommand, ReducerEvent,
    ReplayError, SemanticLedgerEntry, SessionState, reduce, replay_records,
};
use codepursuit_protocol::{
    AssistantItemId, CommandId, DURABLE_EVENT_SCHEMA_VERSION, EventId, EventSequence,
    EventTimestamp, ModelAttemptId, Revision, SessionId, TimestampSource, ToolCallId, TurnId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeJournal, FakeJournalError, FixtureProvider,
    FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest, JournalFailpoint,
};

macro_rules! id {
    ($kind:ident, $value:literal) => {
        $kind::new($value).unwrap()
    };
}

fn command(state: &SessionState, action: ReducerAction) -> ReducerCommand {
    ReducerCommand {
        expected_revision: state.revision(),
        action,
    }
}

fn fake_journal(initial: SessionState) -> FakeJournal {
    FakeJournal::new(
        initial,
        DeterministicClock::new(1_000, 5, id!(TimestampSource, "fixture-journal-clock")).unwrap(),
        DeterministicIds::new("fixture-journal").unwrap(),
    )
}

fn commit_action(journal: &mut FakeJournal, action: ReducerAction) {
    let ledger = match &action {
        ReducerAction::StartTurn { turn_id } => vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "fixture input".to_owned(),
        }],
        ReducerAction::CommitAssistantItem { attempt_id, item } => {
            vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: journal.projection().current_turn().unwrap().id().clone(),
                attempt_id: attempt_id.clone(),
                assistant_item_id: item.assistant_item_id().clone(),
                text: item.text().to_owned(),
                continuation: item.continuation().cloned(),
            }]
        }
        _ => Vec::new(),
    };
    let state = journal.projection().clone();
    let reduction = reduce(&state, command(&state, action)).unwrap();
    let command_id = CommandId::new(format!("command-{}", state.revision().0 + 1)).unwrap();
    journal
        .commit(command_id, state.revision(), reduction, ledger)
        .unwrap();
}

#[test]
fn clocks_and_ids_reproduce_the_same_sequence_from_the_same_seed() {
    let source = id!(TimestampSource, "fixture-clock");
    let mut first_clock = DeterministicClock::new(1_000, 5, source.clone()).unwrap();
    let mut second_clock = DeterministicClock::new(1_000, 5, source).unwrap();

    let first_times = [
        first_clock.next_timestamp().unwrap(),
        first_clock.next_timestamp().unwrap(),
        first_clock.next_timestamp().unwrap(),
    ];
    let second_times = [
        second_clock.next_timestamp().unwrap(),
        second_clock.next_timestamp().unwrap(),
        second_clock.next_timestamp().unwrap(),
    ];
    assert_eq!(first_times, second_times);
    assert_eq!(first_times[0].unix_milliseconds, 1_000);
    assert_eq!(first_times[2].unix_milliseconds, 1_010);

    let mut first_ids = DeterministicIds::new("scenario-a").unwrap();
    let mut second_ids = DeterministicIds::new("scenario-a").unwrap();
    let first = (
        first_ids.next_attempt_id().unwrap(),
        first_ids.next_command_id().unwrap(),
        first_ids.next_event_id().unwrap(),
        first_ids.next_approval_id().unwrap(),
    );
    let second = (
        second_ids.next_attempt_id().unwrap(),
        second_ids.next_command_id().unwrap(),
        second_ids.next_event_id().unwrap(),
        second_ids.next_approval_id().unwrap(),
    );
    assert_eq!(first, second);
    assert_ne!(first.0.as_str(), first.1.as_str());
}

#[test]
fn fixture_provider_replays_typed_signals_and_distinct_terminal_facts() {
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let request = FixtureProviderRequest::Start {
        attempt_id: attempt_id.clone(),
    };
    let exchange = FixtureProviderExchange {
        expected_request: request.clone(),
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: id!(ToolCallId, "call-1"),
                name: "read_file".to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: id!(ToolCallId, "call-1"),
                fragment: "{\"path\":".to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: id!(ToolCallId, "call-1"),
                arguments: "{\"path\":\"README.md\"}".to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![id!(ToolCallId, "call-1")],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    };
    let mut provider = FixtureProvider::new(vec![exchange]);
    let first = provider.send(request).unwrap();
    assert!(matches!(
        &first[1],
        FixtureProviderEvent::ToolArgumentsDelta {
            tool_call_id,
            ..
        } if tool_call_id == &id!(ToolCallId, "call-1")
    ));
    assert!(matches!(
        &first[2],
        FixtureProviderEvent::ToolCallFinalized { .. }
    ));
    assert!(matches!(
        &first[3],
        FixtureProviderEvent::AssistantProposalAccepted { .. }
    ));
    assert!(matches!(
        &first[4],
        FixtureProviderEvent::TransportEnded { .. }
    ));
    assert!(matches!(&first[5], FixtureProviderEvent::Terminal { .. }));
}

#[test]
fn fake_journal_commits_events_ledger_and_projection_atomically() {
    let initial = SessionState::new(id!(SessionId, "session-1"));
    let mut journal = fake_journal(initial.clone());
    let reduction = reduce(
        &initial,
        command(
            &initial,
            ReducerAction::StartTurn {
                turn_id: id!(TurnId, "turn-1"),
            },
        ),
    )
    .unwrap();
    let ledger = vec![SemanticLedgerEntry::UserInputAccepted {
        attachments: Vec::new(),
        turn_id: id!(TurnId, "turn-1"),
        source: codepursuit_core::TurnInputSource::User,
        input: "inspect the repository".to_owned(),
    }];

    let command_id = id!(CommandId, "command-1");
    journal.arm_failpoint(JournalFailpoint::BeforePublish);
    assert_eq!(
        journal.commit(
            command_id.clone(),
            Revision(0),
            reduction.clone(),
            ledger.clone()
        ),
        Err(FakeJournalError::InjectedFailure(
            JournalFailpoint::BeforePublish
        ))
    );
    assert_eq!(journal.projection(), &initial);
    assert!(journal.records().is_empty());
    assert!(journal.ledger().is_empty());

    journal
        .commit(
            command_id.clone(),
            Revision(0),
            reduction.clone(),
            ledger.clone(),
        )
        .unwrap();
    assert_eq!(journal.projection(), reduction.state());
    assert_eq!(journal.records().len(), 1);
    assert_eq!(journal.ledger(), ledger.as_slice());
    let event = &journal.records()[0].events()[0];
    assert_eq!(event.sequence().0, 1);
    assert_eq!(event.timestamp().unix_milliseconds, 1_000);
    assert_eq!(event.timestamp().source.as_str(), "fixture-journal-clock");
    assert_eq!(event.event_id().as_str(), "fixture-journal-event-1");
    let replayed = journal.replay().unwrap();
    assert_eq!(&replayed.projection, reduction.state());
    assert_eq!(replayed.ledger, journal.ledger());

    assert_eq!(
        journal
            .commit(command_id, Revision(0), reduction.clone(), ledger)
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    let other_session = SessionState::new(id!(SessionId, "session-2"));
    let other_reduction = reduce(
        &other_session,
        command(
            &other_session,
            ReducerAction::StartTurn {
                turn_id: id!(TurnId, "turn-1"),
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        journal.commit(
            id!(CommandId, "command-1"),
            Revision(0),
            other_reduction,
            vec![SemanticLedgerEntry::UserInputAccepted {
                attachments: Vec::new(),
                turn_id: id!(TurnId, "turn-1"),
                source: codepursuit_core::TurnInputSource::User,
                input: "inspect the repository".to_owned(),
            }]
        ),
        Err(FakeJournalError::CommandIdConflict { .. })
    ));
    assert!(matches!(
        journal.commit(
            id!(CommandId, "command-1"),
            Revision(0),
            reduction.clone(),
            Vec::new()
        ),
        Err(FakeJournalError::CommandIdConflict { .. })
    ));
    assert!(matches!(
        journal.commit(
            id!(CommandId, "command-2"),
            Revision(0),
            reduction,
            Vec::new()
        ),
        Err(FakeJournalError::RevisionConflict { .. })
    ));
    assert_eq!(journal.records().len(), 1);
}

#[test]
fn invalid_deterministic_inputs_and_unexpected_provider_requests_fail_closed() {
    assert!(DeterministicClock::new(0, -1, id!(TimestampSource, "fixture-clock")).is_err());
    assert!(DeterministicIds::new("   ").is_err());

    let expected = FixtureProviderRequest::Start {
        attempt_id: id!(ModelAttemptId, "attempt-1"),
    };
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: expected,
        events: Vec::new(),
    }]);
    let unexpected = FixtureProviderRequest::Start {
        attempt_id: id!(ModelAttemptId, "attempt-2"),
    };
    assert!(provider.send(unexpected).is_err());
    assert!(provider.transcript().is_empty());
}

#[test]
fn a_multi_record_transaction_advances_the_projection_revision_once() {
    let initial = SessionState::new(id!(SessionId, "session-1"));
    let timestamp = EventTimestamp {
        unix_milliseconds: 1_000,
        source: id!(TimestampSource, "fixture-clock"),
    };
    let transaction = ExecutionTransaction::new(
        id!(CommandId, "command-1"),
        Revision(0),
        Revision(1),
        vec![
            ExecutionEventRecord::new(
                id!(EventId, "event-1"),
                id!(SessionId, "session-1"),
                id!(TurnId, "turn-1"),
                EventSequence(1),
                timestamp.clone(),
                ReducerEvent::TurnStarted {
                    turn_id: id!(TurnId, "turn-1"),
                },
            ),
            ExecutionEventRecord::new(
                id!(EventId, "event-2"),
                id!(SessionId, "session-1"),
                id!(TurnId, "turn-1"),
                EventSequence(2),
                timestamp,
                ReducerEvent::ModelAttemptStarted {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                },
            ),
        ],
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: id!(TurnId, "turn-1"),
            source: codepursuit_core::TurnInputSource::User,
            input: "fixture input".to_owned(),
        }],
    );

    let replayed = replay_records(&initial, &[transaction]).unwrap();
    assert_eq!(replayed.projection.revision(), Revision(1));
    assert_eq!(
        replayed.projection.current_attempt().unwrap().id().as_str(),
        "attempt-1"
    );
}

#[test]
fn replay_rebuilds_attempt_closure_including_internal_journal_facts() {
    let initial = SessionState::new(id!(SessionId, "session-1"));
    let mut journal = fake_journal(initial.clone());
    commit_action(
        &mut journal,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "turn-1"),
        },
    );
    commit_action(
        &mut journal,
        ReducerAction::StartModelAttempt {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    commit_action(
        &mut journal,
        ReducerAction::CommitAssistantItem {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            item: CommittedAssistantItem::new(
                id!(AssistantItemId, "assistant-1"),
                "fixture response",
            )
            .unwrap(),
        },
    );
    commit_action(
        &mut journal,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    commit_action(
        &mut journal,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Completed,
        },
    );
    commit_action(&mut journal, ReducerAction::BeginTurnCommit);
    commit_action(&mut journal, ReducerAction::CommitTurn);

    assert!(journal.records().iter().any(|record| {
        record
            .events()
            .iter()
            .any(|event| matches!(event.event(), ReducerEvent::ProviderTransportEnded { .. }))
    }));
    let transport_record = journal
        .records()
        .iter()
        .flat_map(|record| record.events())
        .find(|event| matches!(event.event(), ReducerEvent::ProviderTransportEnded { .. }))
        .unwrap();
    assert!(transport_record.durable_event_envelope().is_none());
    let durable_envelope = journal.records()[0].events()[0]
        .durable_event_envelope()
        .unwrap();
    assert_eq!(
        durable_envelope.schema_version,
        DURABLE_EVENT_SCHEMA_VERSION
    );
    assert!(
        journal
            .records()
            .iter()
            .any(|record| record.events().iter().any(|event| matches!(
                event.event(),
                ReducerEvent::ModelAttemptTerminalRecorded { .. }
            )))
    );
    let replayed = journal.replay().unwrap();
    assert_eq!(replayed.projection, *journal.projection());
    assert_eq!(replayed.ledger, journal.ledger());
    let replayed_again = replay_records(&initial, journal.records()).unwrap();
    assert_eq!(replayed_again, replayed);

    let mut missing_assistant_ledger = journal.records().to_vec();
    let assistant_index = missing_assistant_ledger
        .iter()
        .position(|transaction| {
            transaction
                .events()
                .iter()
                .any(|record| matches!(record.event(), ReducerEvent::AssistantItemCommitted { .. }))
        })
        .unwrap();
    let assistant = &missing_assistant_ledger[assistant_index];
    missing_assistant_ledger[assistant_index] = ExecutionTransaction::new(
        assistant.command_id().clone(),
        assistant.base_revision(),
        assistant.next_revision(),
        assistant.events().to_vec(),
        Vec::new(),
    );
    assert!(matches!(
        replay_records(&initial, &missing_assistant_ledger),
        Err(ReplayError::LedgerEventMismatch { .. })
    ));
}

#[test]
fn duplicate_commands_event_ids_and_sequence_gaps_fail_without_partial_state() {
    let initial = SessionState::new(id!(SessionId, "session-1"));
    let mut journal = fake_journal(initial.clone());
    commit_action(
        &mut journal,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "turn-1"),
        },
    );

    let mut corrupted = journal.records().to_vec();
    corrupted.push(corrupted[0].clone());
    assert!(matches!(
        replay_records(&initial, &corrupted),
        Err(ReplayError::DuplicateCommandId { .. })
    ));

    let first_transaction = journal.records()[0].clone();
    let first_event = &first_transaction.events()[0];
    let duplicate_event = ExecutionTransaction::new(
        id!(CommandId, "command-2"),
        Revision(1),
        Revision(2),
        vec![ExecutionEventRecord::new(
            first_event.event_id().clone(),
            first_event.session_id().clone(),
            first_event.turn_id().clone(),
            EventSequence(2),
            first_event.timestamp().clone(),
            ReducerEvent::TurnInterrupted,
        )],
        Vec::new(),
    );
    assert!(matches!(
        replay_records(&initial, &[first_transaction.clone(), duplicate_event]),
        Err(ReplayError::DuplicateEventId { .. })
    ));

    let sequence_gap = ExecutionTransaction::new(
        id!(CommandId, "command-2"),
        Revision(1),
        Revision(2),
        vec![ExecutionEventRecord::new(
            id!(EventId, "event-2"),
            first_event.session_id().clone(),
            first_event.turn_id().clone(),
            EventSequence(3),
            first_event.timestamp().clone(),
            ReducerEvent::TurnInterrupted,
        )],
        Vec::new(),
    );
    assert!(matches!(
        replay_records(&initial, &[first_transaction, sequence_gap]),
        Err(ReplayError::SequenceConflict { .. })
    ));
    assert_eq!(initial.revision(), Revision(0));
}
