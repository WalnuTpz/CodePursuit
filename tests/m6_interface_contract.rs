use codepursuit::{
    ExternalApprovalBinding, INTERFACE_PROTOCOL_V1, InterfaceEnvelope, InterfaceError,
    InterfaceQuery, ItemSelector, ProductConfig, RuntimeCommand, ServedCommand, durable_batch,
    encode_command_jsonl, encode_external_approval_command_jsonl,
    encode_local_approval_command_jsonl, encode_query_jsonl, invocation_disclosure_jsonl,
    serve_one_command, serve_one_command_with_local_approvals, snapshot_jsonl,
};
use codepursuit_core::{
    AuthorizationDecision, BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectRecovery, InputAttachmentLineRange,
    InputAttachmentPath, InputAttachmentSelection, IntentDigest, JournalCommit, PlannedEffect,
    ProviderTerminal, ReducerAction, ReducerCommand, RuntimeDriver, RuntimeJournal, RuntimeStep,
    SemanticLedgerEntry, SessionState, Sha256Digest, ToolIntent, ToolPrincipal, ToolPrincipalKind,
    ToolProposal, USER_ASK_OPERATION, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CommandId, EffectId, EventSequence, ModelAttemptId, Revision,
    SessionId, TimestampSource, ToolCallId, ToolResult, ToolResultInjectionBoundary,
    ToolResultSensitivity, TurnId, WorkspaceId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeJournal, RecordingAuthorizer, ScriptedApproval,
};
use serde_json::json;

fn fake_journal(session_id: SessionId) -> FakeJournal {
    FakeJournal::new(
        SessionState::new(session_id),
        DeterministicClock::new(
            1_000,
            1,
            TimestampSource::new("interface-clock".to_owned()).unwrap(),
        )
        .unwrap(),
        DeterministicIds::new("interface-journal").unwrap(),
    )
}

fn commit(
    journal: &mut FakeJournal,
    command_id: CommandId,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let expected = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: expected,
            action,
        },
    )
    .unwrap();
    assert_eq!(
        RuntimeJournal::commit(journal, command_id, expected, reduction, ledger).unwrap(),
        JournalCommit::Committed
    );
}

fn jsonl_envelopes(jsonl: &str) -> Vec<InterfaceEnvelope> {
    jsonl
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn expect_interface_error(result: Result<Option<ServedCommand>, InterfaceError>) -> InterfaceError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("expected interface error"),
    }
}

#[test]
fn provider_retry_snapshot_roundtrips_and_rejects_invalid_fields() {
    let retry = json!({
        "attempt_id": "failed-attempt",
        "retry_at_unix_ms": 1_700_000_000_000_u64,
        "terminal_cause": {
            "kind": "failure", "class": "overload", "code": "service_unavailable", "message": "HTTP 503"
        }
    });
    let snapshot = json!({
        "revision": 4, "context_epoch": 0,
        "turn": {"turn_id": "turn", "state": "active", "pending_approvals": [], "pending_interaction": null},
        "current_provider_retry": retry
    });
    let decoded: codepursuit::RuntimeSnapshot = serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap()["current_provider_retry"],
        snapshot["current_provider_retry"]
    );
    for retry in [
        json!({"attempt_id":"failed-attempt", "retry_at_unix_ms": 1, "terminal_cause": snapshot["current_provider_retry"]["terminal_cause"], "extra": true}),
        json!({"attempt_id":"failed-attempt", "retry_at_unix_ms": 9_007_199_254_740_992_u64, "terminal_cause": snapshot["current_provider_retry"]["terminal_cause"]}),
        json!({"attempt_id":"failed-attempt", "retry_at_unix_ms": 1, "terminal_cause": {"kind":"failure", "class":"overload", "code":"503", "message":"failure", "extra":true}}),
        json!({"attempt_id":"failed-attempt", "retry_at_unix_ms": 1, "terminal_cause": {"kind":"incomplete", "reason":"stopped"}}),
        json!({"attempt_id":"failed-attempt", "retry_at_unix_ms": 1, "terminal_cause": {"kind":"failure", "class":"overload", "code":" \u{85}", "message":"HTTP 503"}}),
        json!({"attempt_id":"failed-attempt", "retry_at_unix_ms": 1, "terminal_cause": {"kind":"failure", "class":"overload", "code":"503", "message":"界".repeat(342)}}),
    ] {
        let mut invalid = snapshot.clone();
        invalid["current_provider_retry"] = retry;
        assert!(serde_json::from_value::<codepursuit::RuntimeSnapshot>(invalid).is_err());
    }
}

#[test]
fn snapshot_reports_local_response_rejection_for_failed_and_interrupted_turns() {
    use codepursuit_core::{ResponseRejection, TurnTerminalState};

    let apply = |state: &SessionState, action| {
        reduce(
            state,
            ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap()
        .into_state()
    };
    for interrupted in [false, true] {
        let session_id = SessionId::new("snapshot-capacity-session").unwrap();
        let turn_id = TurnId::new("snapshot-capacity-turn").unwrap();
        let attempt_id = ModelAttemptId::new("snapshot-capacity-attempt").unwrap();
        let mut state = SessionState::new(session_id);
        state = apply(&state, ReducerAction::StartTurn { turn_id });
        state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        let before = jsonl_envelopes(&snapshot_jsonl(&state, EventSequence(0)).unwrap());
        assert!(
            before[0]
                .payload
                .get("current_attempt_observation")
                .is_none()
        );
        if interrupted {
            state = apply(&state, ReducerAction::RequestTurnInterrupt);
        }
        state = apply(
            &state,
            ReducerAction::RecordRejectedProviderBatch {
                attempt_id: attempt_id.clone(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
                rejection: ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 262_699,
                    limit_bytes: 262_144,
                },
            },
        );
        assert_eq!(
            state.current_turn().unwrap().terminal(),
            Some(if interrupted {
                TurnTerminalState::Interrupted
            } else {
                TurnTerminalState::Failed
            })
        );
        let encoded = snapshot_jsonl(&state, EventSequence(7)).unwrap();
        let envelope = &jsonl_envelopes(&encoded)[0];
        assert_eq!(
            envelope.payload["current_attempt_observation"],
            json!({
                "attempt_id": attempt_id.as_str(),
                "outcome": "completed",
                "response_rejection": {
                    "kind": "replay_capacity_exceeded",
                    "actual_bytes": 262_699,
                    "limit_bytes": 262_144,
                }
            })
        );
        let snapshot: codepursuit::RuntimeSnapshot =
            serde_json::from_value(envelope.payload.clone()).unwrap();
        assert_eq!(
            snapshot
                .current_attempt_observation
                .unwrap()
                .response_rejection,
            Some(ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 262_699,
                limit_bytes: 262_144,
            })
        );
        let mut invalid = envelope.payload.clone();
        invalid["current_attempt_observation"]["response_rejection"]["extra"] = json!(true);
        assert!(serde_json::from_value::<codepursuit::RuntimeSnapshot>(invalid).is_err());

        state = apply(
            &state,
            ReducerAction::StartTurn {
                turn_id: TurnId::new("snapshot-next-turn").unwrap(),
            },
        );
        let next = jsonl_envelopes(&snapshot_jsonl(&state, EventSequence(8)).unwrap());
        assert!(next[0].payload.get("current_attempt_observation").is_none());
    }
}

#[test]
fn snapshot_reports_not_sent_and_rejects_ambiguous_local_observations() {
    use codepursuit_core::ProviderDispatchNotStarted;

    let apply = |state: &SessionState, action| {
        reduce(
            state,
            ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap()
        .into_state()
    };
    let mut state = SessionState::new(SessionId::new("snapshot-not-sent-session").unwrap());
    state = apply(
        &state,
        ReducerAction::StartTurn {
            turn_id: TurnId::new("snapshot-not-sent-turn").unwrap(),
        },
    );
    let attempt_id = ModelAttemptId::new("snapshot-not-sent-attempt").unwrap();
    state = apply(
        &state,
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordProviderDispatchNotStartedAndFail {
            attempt_id,
            dispatch_not_started: ProviderDispatchNotStarted::new("budget exhausted", true)
                .unwrap(),
        },
    );
    let envelope = &jsonl_envelopes(&snapshot_jsonl(&state, EventSequence(3)).unwrap())[0];
    assert_eq!(envelope.payload["turn"]["state"], "failed");
    let expected = json!({
        "attempt_id": "snapshot-not-sent-attempt",
        "outcome": null,
        "dispatch_not_started": {"reason": "budget exhausted", "truncated": true}
    });
    assert_eq!(envelope.payload["current_attempt_observation"], expected);
    let snapshot: codepursuit::RuntimeSnapshot =
        serde_json::from_value(envelope.payload.clone()).unwrap();
    let details = snapshot
        .current_attempt_observation
        .unwrap()
        .dispatch_not_started_details()
        .unwrap();
    assert!(details.0.contains("budget exhausted (reason truncated)"));

    let rejection =
        json!({"kind":"replay_capacity_exceeded","actual_bytes":300000,"limit_bytes":262144});
    for invalid in [
        json!({"attempt_id":"a", "outcome":null}),
        json!({"attempt_id":"a", "outcome":null, "response_rejection":rejection, "dispatch_not_started":{"reason":"x","truncated":false}}),
        json!({"attempt_id":"a", "outcome":"failed", "dispatch_not_started":{"reason":"x","truncated":false}}),
        json!({"attempt_id":"a", "outcome":null, "dispatch_not_started":null}),
        json!({"attempt_id":"a", "outcome":null, "dispatch_not_started":{"reason":"x","truncated":false,"extra":true}}),
        json!({"attempt_id":"a", "outcome":null, "response_rejection":null, "dispatch_not_started":{"reason":"x","truncated":false}}),
    ] {
        assert!(
            serde_json::from_value::<codepursuit::CurrentAttemptObservation>(invalid.clone())
                .is_err(),
            "{invalid}"
        );
    }
    let empty = json!({"attempt_id":"a", "outcome":null, "dispatch_not_started":{"reason":"","truncated":false}});
    let decoded: codepursuit::CurrentAttemptObservation = serde_json::from_value(empty).unwrap();
    assert_eq!(
        decoded.dispatch_not_started_details().unwrap().0,
        "Not sent"
    );
    for reason in ["a".repeat(1024), format!("{}x", "界".repeat(341))] {
        assert_eq!(reason.len(), 1024);
        let observation = json!({"attempt_id":"a", "outcome":null, "dispatch_not_started":{"reason":reason,"truncated":false}});
        assert!(
            serde_json::from_value::<codepursuit::CurrentAttemptObservation>(observation).is_ok()
        );
    }
    let reason = "界".repeat(342);
    assert!(reason.len() > 1024);
    let oversized = json!({"attempt_id":"a", "outcome":null, "dispatch_not_started":{"reason":reason,"truncated":true}});
    assert!(serde_json::from_value::<codepursuit::CurrentAttemptObservation>(oversized).is_err());
}

#[test]
fn invocation_disclosure_uses_one_required_protocol_v1_envelope_with_current_schema() {
    let config = ProductConfig::from_json(
        r#"{
            "schema_version": 2,
            "database_path": "/tmp/codepursuit-disclosure.db",
            "workspace_root": "/tmp/codepursuit-disclosure-workspace",
            "session_id": "disclosure-session",
            "workspace_id": "disclosure-workspace",
            "provider": {
                "kind": "openai",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "provider-destination-v1",
                "account_profile": null,
                "api_revision": "2026-08-24",
                "model": "provider-model",
                "transport_options_fingerprint": "transport-v1",
                "credential_env": "PATH"
            },
            "builtin_policy": "coding",
            "approval_policy": "deny",
            "instruction_policy": "agents",
            "egress": {"expires_at_unix_ms": 42}
        }"#,
    )
    .unwrap();
    let disclosure = config.invocation_disclosure();
    let session_id = SessionId::new("disclosure-session").unwrap();
    let cursor = EventSequence(7);

    let envelopes = jsonl_envelopes(
        &invocation_disclosure_jsonl(session_id.clone(), cursor, &disclosure).unwrap(),
    );

    assert_eq!(envelopes.len(), 1);
    let envelope = &envelopes[0];
    assert_eq!(envelope.protocol, INTERFACE_PROTOCOL_V1);
    assert_eq!(envelope.kind, "invocation.disclosure");
    assert!(envelope.required);
    assert_eq!(envelope.session_id, session_id);
    assert_eq!(envelope.turn_id, None);
    assert_eq!(envelope.sequence, None);
    assert_eq!(envelope.cursor, cursor);
    assert_eq!(
        envelope.payload["schema_version"],
        codepursuit::INVOCATION_DISCLOSURE_SCHEMA_VERSION
    );
    assert_eq!(envelope.payload["collaboration_mode"], "build");
    assert_eq!(envelope.payload, serde_json::to_value(disclosure).unwrap());
}

#[test]
fn recovery_problem_names_only_safe_executable_paths_and_their_limits() {
    let problem = InterfaceError::RecoveryRequired.problem();

    assert_eq!(problem.code, "interface.recovery_required");
    assert!(problem.remediation.contains("codepursuit inspect --config"));
    assert!(problem.remediation.contains("codepursuit export --config"));
    assert!(problem.remediation.contains("codepursuit rewind --config"));
    assert!(problem.remediation.contains("dry-run"));
    assert!(problem.remediation.contains("--apply"));
    assert!(problem.remediation.contains("child Session"));
    assert!(problem.remediation.contains("unmanaged process writes"));
    assert!(problem.remediation.contains("external effects"));
    assert!(problem.remediation.contains("OutcomeUnknown"));
    assert!(
        problem
            .remediation
            .contains("leaving the Session unchanged avoids another CodePursuit mutation")
    );
    assert!(!problem.remediation.contains("mark-applied"));
    assert!(!problem.remediation.contains("reconcile"));
}

#[test]
fn start_turn_attachments_round_trip_and_reject_ambiguous_sources() {
    let session_id = SessionId::new("attachment-interface-session").unwrap();
    let turn_id = TurnId::new("attachment-interface-turn").unwrap();
    let journal = fake_journal(session_id.clone());
    let command = RuntimeCommand::StartTurn {
        command_id: CommandId::new("attachment-interface-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "Use this design".to_owned(),
        attachments: vec![
            InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("design note.txt").unwrap(),
            ),
            InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("/tmp/desktop design.png").unwrap(),
            ),
            InputAttachmentSelection::lines(
                InputAttachmentPath::new("src/notes #1:3.txt").unwrap(),
                InputAttachmentLineRange::new(2, 4).unwrap(),
                Sha256Digest::from_bytes([5; 32]),
            ),
        ],
    };
    let encoded = encode_command_jsonl(
        session_id,
        Some(turn_id.clone()),
        EventSequence(0),
        &command,
    )
    .unwrap();
    let served = serve_one_command(
        &encoded,
        journal.projection(),
        EventSequence(0),
        None,
        1_000,
    )
    .unwrap()
    .unwrap();
    assert!(
        matches!(served.command, RuntimeCommand::StartTurn { attachments, .. }
        if attachments[0].as_str() == "design note.txt"
            && attachments[1].as_str() == "/tmp/desktop design.png"
            && attachments[2].as_str() == "src/notes #1:3.txt"
            && attachments[2].line_range() == Some(InputAttachmentLineRange::new(2, 4).unwrap())
            && attachments[2].expected_digest() == Some(&Sha256Digest::from_bytes([5; 32])))
    );
    let payload = serde_json::from_str::<serde_json::Value>(&encoded).unwrap();
    assert_eq!(
        payload["payload"]["attachments"][2],
        json!({
            "path": "src/notes #1:3.txt",
            "line_start": 2,
            "line_end": 4,
            "expected_sha256": "05".repeat(32),
        })
    );

    let mut envelope: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    let digest = "ab".repeat(32);
    envelope["payload"]["attachments"][0] =
        json!({"path": "design note.txt", "expected_sha256": digest});
    let served = serve_one_command(
        &envelope.to_string(),
        journal.projection(),
        EventSequence(0),
        None,
        1_000,
    )
    .unwrap()
    .unwrap();
    let encoded = encode_command_jsonl(
        journal.projection().session_id().clone(),
        Some(turn_id),
        EventSequence(0),
        &served.command,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
        envelope
    );

    for invalid in [
        json!({"path": "notes.txt"}),
        json!({"path": "notes.txt", "expected_sha256": "a".repeat(63)}),
        json!({"path": "notes.txt", "expected_sha256": "AB".repeat(32)}),
        json!({"path": "notes.txt", "expected_sha256": "zz".repeat(32)}),
        json!({"path": "notes.txt", "expected_sha256": digest, "line_start": 1}),
        json!({"path": "notes.txt", "expected_sha256": digest, "line_end": 1}),
        json!({"path": "notes.txt", "expected_sha256": digest, "line_start": null, "line_end": null}),
        json!({"path": "notes.txt", "expected_sha256": digest, "line_start": 2, "line_end": 1}),
        json!({"path": "notes.txt", "expected_sha256": digest, "unknown": true}),
        json!({"path": "../outside.txt", "expected_sha256": digest}),
        json!({"path": "material:local-source#1", "expected_sha256": digest}),
    ] {
        envelope["payload"]["attachments"] = json!([invalid]);
        assert!(
            serve_one_command(
                &envelope.to_string(),
                journal.projection(),
                EventSequence(0),
                None,
                1_000,
            )
            .is_err(),
            "unexpectedly accepted {invalid}"
        );
    }
    for path in [
        "../outside.png",
        "https://example.com/image.png",
        "/tmp/directory/",
    ] {
        envelope["payload"]["attachments"] = serde_json::json!([path]);
        let error = serve_one_command(
            &envelope.to_string(),
            journal.projection(),
            EventSequence(0),
            None,
            1_000,
        )
        .err()
        .expect("invalid attachment path is rejected before acknowledgement");
        assert!(error.to_string().contains("Workspace-relative paths"));
    }
    envelope["payload"]["attachments"] = json!([{
        "path": "notes.txt",
        "line_start": 1,
        "line_end": 2,
        "expected_sha256": "05".repeat(32),
        "ignored": true,
    }]);
    assert!(
        serve_one_command(
            &envelope.to_string(),
            journal.projection(),
            EventSequence(0),
            None,
            1_000,
        )
        .is_err()
    );

    for attachment in [
        json!("material:local-source#1"),
        json!({
            "path": "material:local-source#1",
            "line_start": 1,
            "line_end": 2,
            "expected_sha256": "05".repeat(32),
        }),
    ] {
        envelope["payload"]["attachments"] = json!([attachment]);
        let error = serve_one_command(
            &envelope.to_string(),
            journal.projection(),
            EventSequence(0),
            None,
            1_000,
        )
        .err()
        .expect("local material paths cannot enter the file attachment protocol");
        assert!(error.to_string().contains("local material selections"));
    }
}

#[test]
fn start_turn_encoder_rejects_material_selection_without_losing_its_range() {
    let session_id = SessionId::new("material-interface-session").unwrap();
    let turn_id = TurnId::new("material-interface-turn").unwrap();
    let blob = codepursuit_core::CasBlobReferenceV1::new(
        Sha256Digest::from_bytes([7; 32]),
        128_000,
        "text/plain",
        codepursuit_core::CasSensitivity::Workspace,
    )
    .unwrap();
    let selection = InputAttachmentSelection::material(
        InputAttachmentPath::material("local-source", 1).unwrap(),
        blob,
        4..8,
    )
    .unwrap();
    let command = RuntimeCommand::StartTurn {
        command_id: CommandId::new("material-interface-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "Use the selected fragment".to_owned(),
        attachments: vec![selection],
    };
    let error = encode_command_jsonl(session_id, Some(turn_id), EventSequence(0), &command)
        .expect_err("Headless cannot encode a local material as a file attachment");
    assert!(error.to_string().contains("local material selections"));
}

#[test]
fn steer_turn_round_trips_and_requires_the_current_outer_turn() {
    let session_id = SessionId::new("steer-interface-session").unwrap();
    let turn_id = TurnId::new("steer-interface-turn").unwrap();
    let state = apply(
        &SessionState::new(session_id.clone()),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
    );
    let command = RuntimeCommand::SteerTurn {
        command_id: CommandId::new("steer-interface-command").unwrap(),
        expected_revision: state.revision(),
        turn_id: turn_id.clone(),
        input: "check the failing test first".to_owned(),
    };
    let encoded = encode_command_jsonl(
        session_id.clone(),
        Some(turn_id.clone()),
        EventSequence(0),
        &command,
    )
    .unwrap();
    let served = serve_one_command(&encoded, &state, EventSequence(0), None, 1_000)
        .unwrap()
        .unwrap();
    assert!(matches!(
        served.command,
        RuntimeCommand::SteerTurn { input, turn_id: bound, .. }
            if input == "check the failing test first" && bound == turn_id
    ));

    let mut wrong_turn: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    wrong_turn["turn_id"] = serde_json::json!("another-turn");
    assert!(matches!(
        serve_one_command(
            &wrong_turn.to_string(),
            &state,
            EventSequence(0),
            None,
            1_000,
        ),
        Err(InterfaceError::TurnMismatch)
    ));
}

#[test]
fn acknowledgement_precedes_outcome_and_cursor_reconnect_deduplicates() {
    let session_id = SessionId::new("interface-session".to_owned()).unwrap();
    let turn_id = TurnId::new("interface-turn".to_owned()).unwrap();
    let start_command_id = CommandId::new("command-start".to_owned()).unwrap();
    let command = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: start_command_id.clone(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "hello".to_owned(),
    };
    let mut journal = fake_journal(session_id.clone());
    let request = encode_command_jsonl(
        session_id.clone(),
        Some(turn_id.clone()),
        EventSequence(0),
        &command,
    )
    .unwrap();

    let served = serve_one_command(
        &request,
        journal.projection(),
        EventSequence(0),
        None,
        1_000,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        &served.command,
        RuntimeCommand::StartTurn { command_id, .. } if command_id == &start_command_id
    ));
    let acknowledgement = jsonl_envelopes(&served.acknowledgement_jsonl);
    assert_eq!(acknowledgement.len(), 1);
    assert_eq!(acknowledgement[0].kind, "command.ack");
    assert_eq!(acknowledgement[0].sequence, None);
    assert_eq!(acknowledgement[0].previous_event_sequence, None);
    assert!(
        durable_batch(journal.records(), EventSequence(0), 1)
            .unwrap()
            .jsonl
            .is_empty()
    );

    commit(
        &mut journal,
        start_command_id,
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "hello".to_owned(),
        }],
    );
    commit(
        &mut journal,
        CommandId::new("command-attempt".to_owned()).unwrap(),
        ReducerAction::StartModelAttempt {
            attempt_id: ModelAttemptId::new("attempt-1".to_owned()).unwrap(),
        },
        Vec::new(),
    );

    let first = durable_batch(journal.records(), EventSequence(0), 1).unwrap();
    let first_events = jsonl_envelopes(&first.jsonl);
    assert_eq!(first_events.len(), 1);
    assert_eq!(first_events[0].kind, "event.durable");
    assert_eq!(first_events[0].sequence, Some(EventSequence(1)));
    assert_eq!(
        first_events[0].previous_event_sequence,
        Some(EventSequence(0))
    );
    assert_eq!(first.cursor, EventSequence(1));
    assert!(first.has_more);

    let second = durable_batch(journal.records(), first.cursor, 1).unwrap();
    let second_events = jsonl_envelopes(&second.jsonl);
    assert_eq!(second_events.len(), 1);
    assert_eq!(second_events[0].sequence, Some(EventSequence(2)));
    assert_eq!(second_events[0].previous_event_sequence, Some(first.cursor));
    assert_eq!(second.cursor, EventSequence(2));
    assert!(!second.has_more);

    let reconnected = durable_batch(journal.records(), second.cursor, 1).unwrap();
    assert!(reconnected.jsonl.is_empty());
    assert_eq!(reconnected.cursor, EventSequence(2));

    let snapshot = jsonl_envelopes(&snapshot_jsonl(journal.projection(), second.cursor).unwrap());
    assert_eq!(snapshot[0].protocol, INTERFACE_PROTOCOL_V1);
    assert_eq!(snapshot[0].kind, "snapshot");
    assert_eq!(snapshot[0].session_id, session_id);
    assert_eq!(snapshot[0].turn_id, Some(turn_id));
    assert_eq!(snapshot[0].cursor, EventSequence(2));
}

fn apply(state: &SessionState, action: ReducerAction) -> SessionState {
    reduce(
        state,
        ReducerCommand {
            expected_revision: state.revision(),
            action,
        },
    )
    .unwrap()
    .into_state()
}

fn pending_approval_state() -> (SessionState, ToolIntent, ApprovalId) {
    let session_id = SessionId::new("approval-session".to_owned()).unwrap();
    let turn_id = TurnId::new("approval-turn".to_owned()).unwrap();
    let attempt_id = ModelAttemptId::new("approval-attempt".to_owned()).unwrap();
    let tool_call_id = ToolCallId::new("approval-call".to_owned()).unwrap();
    let effect_id = EffectId::new("approval-effect".to_owned()).unwrap();
    let approval_id = ApprovalId::new("approval-1".to_owned()).unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            BUILTIN_TOOL_PRINCIPAL_ID_V1,
            WorkspaceId::new("approval-workspace".to_owned()).unwrap(),
        )
        .unwrap(),
        "fixture.tool",
        "{}",
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id,
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let mut state = SessionState::new(session_id);
    state = apply(&state, ReducerAction::StartTurn { turn_id });
    state = apply(
        &state,
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(tool_call_id.clone(), "fixture.tool", "{}").unwrap(),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
    );
    state = apply(
        &state,
        ReducerAction::RequestToolApproval {
            attempt_id,
            tool_call_id,
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
    );
    (state, intent, approval_id)
}

fn pending_user_interaction_state() -> (SessionState, ToolIntent) {
    let session_id = SessionId::new("interaction-session").unwrap();
    let turn_id = TurnId::new("interaction-turn").unwrap();
    let attempt_id = ModelAttemptId::new("interaction-attempt").unwrap();
    let tool_call_id = ToolCallId::new("interaction-call").unwrap();
    let effect_id = EffectId::new("interaction-effect").unwrap();
    let arguments =
        r#"{"schema_version":1,"question":"Choose a lane","choices":["fast","careful"]}"#;
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            BUILTIN_TOOL_PRINCIPAL_ID_V1,
            WorkspaceId::new("interaction-workspace").unwrap(),
        )
        .unwrap(),
        USER_ASK_OPERATION,
        arguments,
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let mut state = SessionState::new(session_id);
    state = apply(&state, ReducerAction::StartTurn { turn_id });
    state = apply(
        &state,
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordProviderBatch {
            continuation_offer: None,
            observation: None,
            attempt_id: attempt_id.clone(),
            assistant_items: Vec::new(),
            proposals: vec![
                ToolProposal::new(tool_call_id.clone(), USER_ASK_OPERATION, arguments).unwrap(),
            ],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::completed(),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
    );
    state = apply(
        &state,
        ReducerAction::PrepareToolEffect {
            attempt_id,
            tool_call_id,
            intent_digest: intent.digest().clone(),
            effect_id,
        },
    );
    (state, intent)
}

#[test]
fn user_response_is_bound_to_the_prepared_question() {
    let (state, intent) = pending_user_interaction_state();
    let turn = state.current_turn().unwrap();
    let turn_id = turn.id().clone();
    let tool_call_id = turn.attempts()[0].tool_calls()[0].tool_call_id().clone();
    let snapshot = jsonl_envelopes(&snapshot_jsonl(&state, EventSequence(0)).unwrap());
    assert_eq!(
        snapshot[0].payload["turn"]["pending_interaction"],
        json!({
            "tool_call_id": tool_call_id.as_str(),
            "intent_digest": intent.digest().as_str(),
            "question": "Choose a lane",
            "choices": ["fast", "careful"]
        })
    );

    let response = RuntimeCommand::UserResponse {
        command_id: CommandId::new("interaction-response").unwrap(),
        expected_revision: state.revision(),
        tool_call_id: tool_call_id.clone(),
        intent_digest: intent.digest().clone(),
        answer: "fast".to_owned(),
    };
    let request = encode_command_jsonl(
        state.session_id().clone(),
        Some(turn_id.clone()),
        EventSequence(0),
        &response,
    )
    .unwrap();
    let accepted = serve_one_command(&request, &state, EventSequence(0), None, 1_000)
        .unwrap()
        .unwrap();
    assert!(
        matches!(accepted.command, RuntimeCommand::UserResponse { answer, .. } if answer == "fast")
    );

    let answer_result = ToolResult::text(
        "fast",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .unwrap();
    let attempt_id = state.current_turn().unwrap().attempts()[0].id().clone();
    let effect_id = state.current_turn().unwrap().attempts()[0].tool_calls()[0]
        .effect()
        .unwrap()
        .effect_id()
        .clone();
    let responded = apply(
        &state,
        ReducerAction::RecordUserInteractionResponse {
            turn_id: turn_id.clone(),
            attempt_id,
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            effect_id,
            result: answer_result,
        },
    );
    let recovery = RuntimeCommand::UserResponse {
        command_id: CommandId::new("interaction-response-retry").unwrap(),
        expected_revision: responded.revision(),
        tool_call_id: tool_call_id.clone(),
        intent_digest: intent.digest().clone(),
        answer: "fast".to_owned(),
    };
    let recovery = encode_command_jsonl(
        responded.session_id().clone(),
        Some(turn_id.clone()),
        EventSequence(0),
        &recovery,
    )
    .unwrap();
    assert!(serve_one_command(&recovery, &responded, EventSequence(0), None, 1_000).is_ok());
    let recovery_snapshot = jsonl_envelopes(
        &snapshot_jsonl(&responded, EventSequence(0)).expect("response recovery is visible"),
    );
    assert_eq!(
        recovery_snapshot[0].payload["turn"]["pending_interaction"]["question"],
        "Choose a lane"
    );

    let changed_answer = RuntimeCommand::UserResponse {
        command_id: CommandId::new("interaction-changed-answer").unwrap(),
        expected_revision: responded.revision(),
        tool_call_id: tool_call_id.clone(),
        intent_digest: intent.digest().clone(),
        answer: "careful".to_owned(),
    };
    let changed_answer = encode_command_jsonl(
        responded.session_id().clone(),
        Some(turn_id.clone()),
        EventSequence(0),
        &changed_answer,
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &changed_answer,
            &responded,
            EventSequence(0),
            None,
            1_000,
        ))
        .code(),
        "interface.user_interaction_not_pending"
    );

    let retry_result = ToolResult::text(
        "fast",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .unwrap();
    let retry_turn_id = responded.current_turn().unwrap().id().clone();
    let retry_attempt_id = responded.current_turn().unwrap().attempts()[0].id().clone();
    let mut recovered = FakeJournal::new(
        responded,
        DeterministicClock::new(
            2_000,
            1,
            TimestampSource::new("interaction-recovery-clock").unwrap(),
        )
        .unwrap(),
        DeterministicIds::new("interaction-recovery-journal").unwrap(),
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut runtime_ids = DeterministicIds::new("interaction-recovery-runtime").unwrap();
    let mut planner = codepursuit_testkit::FakeToolPlanner::ordered(
        "unused",
        "{}",
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let step = RuntimeDriver::default()
        .respond_to_user_interaction_step(
            &mut recovered,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            retry_turn_id,
            retry_attempt_id,
            tool_call_id.clone(),
            intent.digest().clone(),
            retry_result,
        )
        .unwrap();
    assert!(matches!(step, RuntimeStep::ProviderDispatch { .. }));
    assert!(
        recovered.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
            .committed_outcome()
            .is_some()
    );

    let wrong = RuntimeCommand::UserResponse {
        command_id: CommandId::new("interaction-wrong-digest").unwrap(),
        expected_revision: state.revision(),
        tool_call_id,
        intent_digest: IntentDigest::new("wrong-digest").unwrap(),
        answer: "fast".to_owned(),
    };
    let wrong = encode_command_jsonl(
        state.session_id().clone(),
        Some(turn_id),
        EventSequence(0),
        &wrong,
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &wrong,
            &state,
            EventSequence(0),
            None,
            1_000,
        ))
        .code(),
        "interface.user_interaction_not_pending"
    );
}

#[test]
fn external_approval_is_bound_to_pending_intent_and_expiry() {
    let (state, intent, approval_id) = pending_approval_state();
    let turn_id = state.current_turn().unwrap().id().clone();
    let command = RuntimeCommand::Approval {
        command_id: CommandId::new("approval-command".to_owned()).unwrap(),
        expected_revision: state.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    assert_eq!(
        encode_command_jsonl(
            state.session_id().clone(),
            Some(turn_id.clone()),
            EventSequence(0),
            &command,
        )
        .unwrap_err()
        .code(),
        "interface.invalid_envelope"
    );
    let request = encode_external_approval_command_jsonl(
        state.session_id().clone(),
        turn_id,
        EventSequence(0),
        &command,
        "response-token",
    )
    .unwrap();
    let other_intent = ToolIntent::new(
        ToolCallId::new("other-call".to_owned()).unwrap(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "other",
            WorkspaceId::new("approval-workspace".to_owned()).unwrap(),
        )
        .unwrap(),
        "fixture.other",
        "{}",
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("other-effect".to_owned()).unwrap(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();

    let wrong_intent =
        ExternalApprovalBinding::new("response-token", other_intent.digest().clone(), 2_000)
            .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &request,
            &state,
            EventSequence(0),
            Some(&wrong_intent),
            1_000,
        ))
        .code(),
        "interface.approval_binding_mismatch"
    );

    let expired =
        ExternalApprovalBinding::new("response-token", intent.digest().clone(), 1_000).unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &request,
            &state,
            EventSequence(0),
            Some(&expired),
            1_000,
        ))
        .code(),
        "interface.approval_expired"
    );

    let valid =
        ExternalApprovalBinding::new("response-token", intent.digest().clone(), 2_000).unwrap();
    let denial_note = "change the input guard before retrying  ";
    let deny_with_note = RuntimeCommand::Approval {
        command_id: CommandId::new("approval-deny-note-command").unwrap(),
        expected_revision: state.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::Deny,
        rejection_note: Some(denial_note.to_owned()),
    };
    let deny_with_note = encode_external_approval_command_jsonl(
        state.session_id().clone(),
        state.current_turn().unwrap().id().clone(),
        EventSequence(0),
        &deny_with_note,
        "response-token",
    )
    .unwrap();
    let accepted = serve_one_command(
        &deny_with_note,
        &state,
        EventSequence(0),
        Some(&valid),
        1_000,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        accepted.command,
        RuntimeCommand::Approval {
            decision: ApprovalDecision::Deny,
            rejection_note: Some(note),
            ..
        } if note == denial_note
    ));

    let invalid_allow_note = RuntimeCommand::Approval {
        command_id: CommandId::new("approval-allow-note-command").unwrap(),
        expected_revision: state.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: Some("this note is deny-only".to_owned()),
    };
    let invalid_allow_note = encode_external_approval_command_jsonl(
        state.session_id().clone(),
        state.current_turn().unwrap().id().clone(),
        EventSequence(0),
        &invalid_allow_note,
        "response-token",
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &invalid_allow_note,
            &state,
            EventSequence(0),
            Some(&valid),
            1_000,
        ))
        .code(),
        "interface.invalid_envelope"
    );

    let accepted = serve_one_command(&request, &state, EventSequence(0), Some(&valid), 1_000)
        .unwrap()
        .unwrap();
    assert_eq!(
        jsonl_envelopes(&accepted.acknowledgement_jsonl)[0].kind,
        "command.ack"
    );

    let attempt_id = state.current_turn().unwrap().attempts()[0].id().clone();
    let tool_call_id = state.current_turn().unwrap().attempts()[0].tool_calls()[0]
        .tool_call_id()
        .clone();
    let resolved = apply(
        &state,
        ReducerAction::ResolveToolApproval {
            attempt_id,
            tool_call_id,
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
    );
    let replay = RuntimeCommand::Approval {
        command_id: CommandId::new("approval-replay-command").unwrap(),
        expected_revision: resolved.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    let replay = encode_external_approval_command_jsonl(
        resolved.session_id().clone(),
        resolved.current_turn().unwrap().id().clone(),
        EventSequence(0),
        &replay,
        "response-token",
    )
    .unwrap();
    assert!(serve_one_command(&replay, &resolved, EventSequence(0), Some(&valid), 1_000).is_ok());
    let conflicting_replay = RuntimeCommand::Approval {
        command_id: CommandId::new("approval-conflicting-replay").unwrap(),
        expected_revision: resolved.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::Deny,
        rejection_note: None,
    };
    let conflicting_replay = encode_external_approval_command_jsonl(
        resolved.session_id().clone(),
        resolved.current_turn().unwrap().id().clone(),
        EventSequence(0),
        &conflicting_replay,
        "response-token",
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &conflicting_replay,
            &resolved,
            EventSequence(0),
            Some(&valid),
            1_000,
        ))
        .code(),
        "interface.approval_not_pending"
    );

    let interrupting = apply(&state, ReducerAction::RequestTurnInterrupt);
    let snapshot: InterfaceEnvelope = serde_json::from_str(
        snapshot_jsonl(&interrupting, EventSequence(0))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(snapshot.payload["turn"]["pending_approvals"], json!([]));
    let interrupted_response = RuntimeCommand::Approval {
        command_id: CommandId::new("approval-after-interrupt").unwrap(),
        expected_revision: interrupting.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    let interrupted_response = encode_external_approval_command_jsonl(
        interrupting.session_id().clone(),
        interrupting.current_turn().unwrap().id().clone(),
        EventSequence(0),
        &interrupted_response,
        "response-token",
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &interrupted_response,
            &interrupting,
            EventSequence(0),
            Some(&valid),
            1_000,
        ))
        .code(),
        "interface.approval_not_pending"
    );

    let standing_grant = RuntimeCommand::Approval {
        command_id: CommandId::new("standing-grant-command".to_owned()).unwrap(),
        expected_revision: state.revision(),
        approval_id,
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::StandingGrant,
        rejection_note: None,
    };
    let standing_grant_request = encode_external_approval_command_jsonl(
        state.session_id().clone(),
        state.current_turn().unwrap().id().clone(),
        EventSequence(0),
        &standing_grant,
        "response-token",
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command(
            &standing_grant_request,
            &state,
            EventSequence(0),
            Some(&valid),
            1_000,
        ))
        .code(),
        "interface.unsupported_approval_decision"
    );
}

#[test]
fn local_approval_authority_is_selected_outside_the_wire_and_external_proof_stays_required() {
    let (state, intent, approval_id) = pending_approval_state();
    let turn_id = state.current_turn().unwrap().id().clone();
    let command = RuntimeCommand::Approval {
        command_id: CommandId::new("local-approval-command").unwrap(),
        expected_revision: state.revision(),
        approval_id: approval_id.clone(),
        intent_digest: intent.digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    let local_request = encode_local_approval_command_jsonl(
        state.session_id().clone(),
        turn_id.clone(),
        EventSequence(0),
        &command,
    )
    .unwrap();
    let local_envelope: InterfaceEnvelope = serde_json::from_str(local_request.trim()).unwrap();
    assert!(local_envelope.payload.get("response_token").is_none());
    assert!(
        serve_one_command_with_local_approvals(&local_request, &state, EventSequence(0), 1_000,)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        expect_interface_error(serve_one_command(
            &local_request,
            &state,
            EventSequence(0),
            None,
            1_000,
        ))
        .code(),
        "interface.approval_binding_missing"
    );

    let external_request = encode_external_approval_command_jsonl(
        state.session_id().clone(),
        turn_id,
        EventSequence(0),
        &command,
        "response-token",
    )
    .unwrap();
    assert_eq!(
        expect_interface_error(serve_one_command_with_local_approvals(
            &external_request,
            &state,
            EventSequence(0),
            1_000,
        ))
        .code(),
        "interface.approval_authority_mismatch"
    );
}

#[test]
fn headless_query_encoder_uses_current_v1_envelopes_and_separate_payloads() {
    let (state, intent, approval_id) = pending_approval_state();
    let turn_id = state.current_turn().unwrap().id().clone();
    let preview = encode_query_jsonl(
        state.session_id().clone(),
        turn_id.clone(),
        EventSequence(11),
        &InterfaceQuery::PreviewApproval {
            command_id: CommandId::new("query-preview-command").unwrap(),
            expected_revision: state.revision(),
            approval_id,
            intent_digest: intent.digest().clone(),
        },
    )
    .unwrap();
    let preview: InterfaceEnvelope = serde_json::from_str(preview.trim()).unwrap();
    assert_eq!(preview.kind, "command.preview_approval");
    assert_eq!(preview.turn_id.as_ref(), Some(&turn_id));
    assert_eq!(preview.cursor, EventSequence(11));
    assert_eq!(preview.payload["expected_revision"], state.revision().0);
    assert_eq!(preview.payload["command_id"], "query-preview-command");

    let read = encode_query_jsonl(
        state.session_id().clone(),
        turn_id,
        EventSequence(11),
        &InterfaceQuery::ReadItem {
            command_id: CommandId::new("query-read-command").unwrap(),
            item: ItemSelector::Assistant {
                assistant_item_id: codepursuit_protocol::AssistantItemId::new("assistant-item")
                    .unwrap(),
            },
            offset: 4,
            limit: 1_024,
        },
    )
    .unwrap();
    let read: InterfaceEnvelope = serde_json::from_str(read.trim()).unwrap();
    assert_eq!(read.kind, "command.read_item");
    assert_eq!(read.payload["offset"], 4);
    assert_eq!(read.payload["limit"], 1_024);
    assert_eq!(read.payload["item"]["kind"], "assistant");
}

#[test]
fn approval_rejection_note_is_deny_only_nonblank_and_bounded() {
    let (state, intent, approval_id) = pending_approval_state();
    let turn_id = state.current_turn().unwrap().id().clone();
    let binding =
        ExternalApprovalBinding::new("response-token", intent.digest().clone(), 2_000).unwrap();
    let request = |decision, rejection_note| {
        let command = RuntimeCommand::Approval {
            command_id: CommandId::new("approval-note-command").unwrap(),
            expected_revision: state.revision(),
            approval_id: approval_id.clone(),
            intent_digest: intent.digest().clone(),
            decision,
            rejection_note,
        };
        encode_external_approval_command_jsonl(
            state.session_id().clone(),
            turn_id.clone(),
            EventSequence(0),
            &command,
            "response-token",
        )
        .unwrap()
    };
    let accepted = serve_one_command(
        &request(
            ApprovalDecision::Deny,
            Some("change this exact line  ".to_owned()),
        ),
        &state,
        EventSequence(0),
        Some(&binding),
        1_000,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        accepted.command,
        RuntimeCommand::Approval {
            decision: ApprovalDecision::Deny,
            rejection_note: Some(note),
            ..
        } if note == "change this exact line  "
    ));

    let at_limit = "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES);
    let accepted = serve_one_command(
        &request(ApprovalDecision::Deny, Some(at_limit.clone())),
        &state,
        EventSequence(0),
        Some(&binding),
        1_000,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        accepted.command,
        RuntimeCommand::Approval {
            rejection_note: Some(note),
            ..
        } if note.len() == codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES
    ));

    for (decision, note) in [
        (ApprovalDecision::Deny, Some(" \t\n ".to_owned())),
        (
            ApprovalDecision::Deny,
            Some("x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES + 1)),
        ),
    ] {
        assert_eq!(
            expect_interface_error(serve_one_command(
                &request(decision, note),
                &state,
                EventSequence(0),
                Some(&binding),
                1_000,
            ))
            .code(),
            "interface.invalid_envelope"
        );
    }
}

#[test]
fn public_command_entry_points_validate_raw_lines_and_reject_queries() {
    let (state, intent, approval_id) = pending_approval_state();
    let cursor = EventSequence(0);

    for result in [
        serve_one_command("{", &state, cursor, None, 0),
        serve_one_command_with_local_approvals("{", &state, cursor, 0),
    ] {
        assert!(matches!(
            expect_interface_error(result),
            InterfaceError::Json(_)
        ));
    }

    let observe = RuntimeCommand::Observe {
        command_id: CommandId::new("entry-bound-observe").unwrap(),
    };
    let mut at_limit =
        encode_command_jsonl(state.session_id().clone(), None, cursor, &observe).unwrap();
    at_limit.push_str(&" ".repeat(codepursuit::MAX_INTERFACE_JSONL_BYTES - at_limit.len()));
    for result in [
        serve_one_command(&at_limit, &state, cursor, None, 0),
        serve_one_command_with_local_approvals(&at_limit, &state, cursor, 0),
    ] {
        assert!(result.unwrap().is_some());
    }
    let over_limit = format!("{at_limit} ");
    for result in [
        serve_one_command(&over_limit, &state, cursor, None, 0),
        serve_one_command_with_local_approvals(&over_limit, &state, cursor, 0),
    ] {
        assert_eq!(
            expect_interface_error(result),
            InterfaceError::MessageTooLarge
        );
    }

    let turn_id = state.current_turn().unwrap().id().clone();
    let queries = [
        (
            "command.preview_approval",
            InterfaceQuery::PreviewApproval {
                command_id: CommandId::new("entry-preview").unwrap(),
                expected_revision: state.revision(),
                approval_id,
                intent_digest: intent.digest().clone(),
            },
        ),
        (
            "command.read_item",
            InterfaceQuery::ReadItem {
                command_id: CommandId::new("entry-read").unwrap(),
                item: ItemSelector::Assistant {
                    assistant_item_id: codepursuit_protocol::AssistantItemId::new("entry-item")
                        .unwrap(),
                },
                offset: 0,
                limit: 1,
            },
        ),
    ];
    for (kind, query) in queries {
        let line = encode_query_jsonl(state.session_id().clone(), turn_id.clone(), cursor, &query)
            .unwrap();
        for result in [
            serve_one_command(&line, &state, cursor, None, 0),
            serve_one_command_with_local_approvals(&line, &state, cursor, 0),
        ] {
            assert_eq!(
                expect_interface_error(result),
                InterfaceError::UnknownRequiredKind(kind.to_owned())
            );
        }
    }
}

#[test]
fn unknown_optional_notification_is_ignored_and_required_command_is_rejected() {
    let session_id = SessionId::new("unknown-session".to_owned()).unwrap();
    let state = SessionState::new(session_id.clone());
    let envelope = |kind: &str, required: bool| InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: kind.to_owned(),
        required,
        session_id: session_id.clone(),
        turn_id: None,
        sequence: None,
        previous_event_sequence: None,
        cursor: EventSequence(0),
        payload: json!({"future": true}),
    };

    let optional = serde_json::to_string(&envelope("notification.future", false)).unwrap();
    assert!(
        serve_one_command(&optional, &state, EventSequence(0), None, 0)
            .unwrap()
            .is_none()
    );

    let required = serde_json::to_string(&envelope("command.future", true)).unwrap();
    let error = expect_interface_error(serve_one_command(
        &required,
        &state,
        EventSequence(0),
        None,
        0,
    ));
    assert!(matches!(error, InterfaceError::UnknownRequiredKind(_)));
    assert_eq!(error.problem().code, "interface.unknown_required_kind");
}
