use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRejectionFeedback, ApprovalRequestedPayload,
    ApprovalResolvedPayload, AssistantItemCommittedPayload, AssistantItemId,
    CanonicalDigestInputVersion, CanonicalToolOutcome, CommandId, ContextCompactedPayload,
    ContextEpoch, DURABLE_EVENT_SCHEMA_VERSION, DurableEvent, DurableEventEnvelope,
    EffectDisposition, EffectExecutionStartedPayload, EffectId, EffectNotExecuted,
    EffectNotExecutedReason, EffectOutcome, EffectOutcomeRecordedPayload, EffectPreparedPayload,
    EffectToolOutcome, EffectsToolOutcome, EventId, EventSequence, EventTimestamp, LocalShellScope,
    LocalShellStartedPayload, MAX_TOOL_RESULT_BYTES, McpResultMetadata, McpResultReference,
    McpResultRepresentation, ModelAttemptId, ModelAttemptStartedPayload, NotExecutedToolOutcome,
    PROVIDER_LIVE_SIGNAL_SCHEMA_VERSION, ProviderLiveSignal, ProviderLiveToolCall,
    RecoveryRequiredPayload, SessionId, TimestampSource, ToolCallId, ToolNotExecutedReason,
    ToolOutcomeCommittedPayload, ToolOutputReference, ToolOutputStream,
    ToolProposalRecordedPayload, ToolResult, ToolResultContent, ToolResultInjectionBoundary,
    ToolResultSensitivity, TurnCommitStartedPayload, TurnCommittedPayload, TurnFailedPayload,
    TurnFailureReason, TurnId, TurnInterruptedPayload, TurnStartedPayload, WebSourceMetadata,
    WebSourceReference, WebSourceRepresentation, WorkspaceId, WorkspaceMutationAppliedPayload,
    WorkspaceMutationFinalizedPayload, WorkspaceMutationId, WorkspaceMutationPreparedPayload,
};
use serde_json::{Value, json};

macro_rules! id {
    ($kind:ident, $value:literal) => {
        $kind::new($value).unwrap()
    };
}

fn event_envelope(event: DurableEvent) -> DurableEventEnvelope {
    DurableEventEnvelope {
        schema_version: DURABLE_EVENT_SCHEMA_VERSION,
        event_id: id!(EventId, "event-1"),
        session_id: id!(SessionId, "session-1"),
        turn_id: id!(TurnId, "turn-1"),
        sequence: EventSequence(3),
        timestamp: EventTimestamp {
            unix_milliseconds: 1_800_000_000_000,
            source: id!(TimestampSource, "deterministic-test-clock"),
        },
        canonical_digest_input_version: CanonicalDigestInputVersion(1),
        event,
    }
}

fn all_durable_events() -> Vec<(&'static str, DurableEvent)> {
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let tool_call_id = id!(ToolCallId, "call-1");
    let effect_id = id!(EffectId, "effect-1");
    let mutation_id = id!(WorkspaceMutationId, "mutation-1");
    vec![
        (
            "TurnStarted",
            DurableEvent::TurnStarted(TurnStartedPayload {}),
        ),
        (
            "LocalShellStarted",
            DurableEvent::LocalShellStarted(LocalShellStartedPayload {
                turn_id: id!(TurnId, "local-shell-turn"),
                command: "printf hello".to_owned(),
                scope: LocalShellScope::Workspace,
            }),
        ),
        (
            "LocalShellOutcomeCommitted",
            DurableEvent::LocalShellOutcomeCommitted(
                codepursuit_protocol::LocalShellOutcomeCommittedPayload {
                    turn_id: id!(TurnId, "local-shell-turn"),
                    outcome: EffectOutcome::OutcomeUnknown,
                    result: None,
                },
            ),
        ),
        (
            "ModelAttemptStarted",
            DurableEvent::ModelAttemptStarted(ModelAttemptStartedPayload {
                attempt_id: attempt_id.clone(),
            }),
        ),
        (
            "AssistantItemCommitted",
            DurableEvent::AssistantItemCommitted(AssistantItemCommittedPayload {
                attempt_id: attempt_id.clone(),
                assistant_item_id: id!(AssistantItemId, "assistant-item-1"),
            }),
        ),
        (
            "ToolProposalRecorded",
            DurableEvent::ToolProposalRecorded(ToolProposalRecordedPayload {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
            }),
        ),
        (
            "ApprovalRequested",
            DurableEvent::ApprovalRequested(ApprovalRequestedPayload {
                approval_id: id!(ApprovalId, "approval-1"),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
            }),
        ),
        (
            "ApprovalResolved",
            DurableEvent::ApprovalResolved(ApprovalResolvedPayload {
                approval_id: id!(ApprovalId, "approval-1"),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            }),
        ),
        (
            "EffectPrepared",
            DurableEvent::EffectPrepared(EffectPreparedPayload {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                effect_id: effect_id.clone(),
            }),
        ),
        (
            "EffectExecutionStarted",
            DurableEvent::EffectExecutionStarted(EffectExecutionStartedPayload {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                effect_id: effect_id.clone(),
            }),
        ),
        (
            "EffectOutcomeRecorded",
            DurableEvent::EffectOutcomeRecorded(EffectOutcomeRecordedPayload {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                effect_id: effect_id.clone(),
                outcome: EffectOutcome::Applied,
                result: None,
            }),
        ),
        (
            "WorkspaceMutationPrepared",
            DurableEvent::WorkspaceMutationPrepared(WorkspaceMutationPreparedPayload {
                mutation_id: mutation_id.clone(),
                effect_id,
            }),
        ),
        (
            "WorkspaceMutationApplied",
            DurableEvent::WorkspaceMutationApplied(WorkspaceMutationAppliedPayload {
                mutation_id: mutation_id.clone(),
            }),
        ),
        (
            "WorkspaceMutationFinalized",
            DurableEvent::WorkspaceMutationFinalized(WorkspaceMutationFinalizedPayload {
                mutation_id,
            }),
        ),
        (
            "ToolOutcomeCommitted",
            DurableEvent::ToolOutcomeCommitted(ToolOutcomeCommittedPayload {
                attempt_id,
                tool_call_id,
                outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                    reason: ToolNotExecutedReason::ApprovalDenied,
                }),
            }),
        ),
        (
            "ContextCompacted",
            DurableEvent::ContextCompacted(ContextCompactedPayload {
                context_epoch: ContextEpoch(2),
            }),
        ),
        (
            "TurnCommitStarted",
            DurableEvent::TurnCommitStarted(TurnCommitStartedPayload {}),
        ),
        (
            "TurnCommitted",
            DurableEvent::TurnCommitted(TurnCommittedPayload {}),
        ),
        (
            "TurnInterrupted",
            DurableEvent::TurnInterrupted(TurnInterruptedPayload {}),
        ),
        (
            "TurnFailed",
            DurableEvent::TurnFailed(TurnFailedPayload { reason: None }),
        ),
        (
            "RecoveryRequired",
            DurableEvent::RecoveryRequired(RecoveryRequiredPayload {}),
        ),
    ]
}

#[test]
fn provider_live_signal_has_one_versioned_snapshot_shape() {
    let signal = ProviderLiveSignal::new(
        id!(ModelAttemptId, "attempt-live"),
        "hello".to_owned(),
        "because".to_owned(),
        vec![ProviderLiveToolCall {
            tool_call_id: id!(ToolCallId, "call-live"),
            name: "workspace.read".to_owned(),
            arguments: r#"{"path":"README.md"}"#.to_owned(),
        }],
    );
    let encoded = serde_json::to_value(&signal).unwrap();
    assert_eq!(
        encoded,
        json!({
            "schema_version": {"major": 1, "minor": 0},
            "attempt_id": "attempt-live",
            "assistant_text": "hello",
            "public_reasoning": "because",
            "tool_calls": [{
                "tool_call_id": "call-live",
                "name": "workspace.read",
                "arguments": r#"{"path":"README.md"}"#
            }],
            "response_bytes": 0
        })
    );
    assert_eq!(
        serde_json::from_value::<ProviderLiveSignal>(encoded).unwrap(),
        signal
    );

    let mut unsupported = serde_json::to_value(&signal).unwrap();
    unsupported["schema_version"] = json!({"major": 2, "minor": 0});
    assert!(serde_json::from_value::<ProviderLiveSignal>(unsupported).is_err());
    assert_eq!(signal.schema_version, PROVIDER_LIVE_SIGNAL_SCHEMA_VERSION);
}

#[test]
fn durable_event_has_one_versioned_golden_shape() {
    let event = serde_json::to_value(event_envelope(DurableEvent::TurnStarted(
        TurnStartedPayload {},
    )))
    .unwrap();
    assert_eq!(
        event,
        json!({
            "schema_version": {"major": 1, "minor": 7},
            "event_id": "event-1",
            "session_id": "session-1",
            "turn_id": "turn-1",
            "sequence": 3,
            "timestamp": {
                "unix_milliseconds": 1_800_000_000_000_i64,
                "source": "deterministic-test-clock"
            },
            "canonical_digest_input_version": 1,
            "event": {"kind": "TurnStarted", "payload": {}}
        })
    );
}

#[test]
fn durable_event_envelopes_require_the_exact_current_schema() {
    let envelope = event_envelope(DurableEvent::TurnStarted(TurnStartedPayload {}));
    let encoded = serde_json::to_value(&envelope).unwrap();
    assert_eq!(
        serde_json::from_value::<DurableEventEnvelope>(encoded.clone()).unwrap(),
        envelope
    );
    for unsupported in [
        json!({"major": 1, "minor": 0}),
        json!({"major": 1, "minor": 1}),
        json!({"major": 1, "minor": 2}),
        json!({"major": 1, "minor": 3}),
        json!({"major": 1, "minor": 4}),
        json!({"major": 1, "minor": 5}),
        json!({"major": 1, "minor": 6}),
        json!({"major": 1, "minor": 8}),
        json!({"major": 2, "minor": 0}),
    ] {
        let mut mislabeled = encoded.clone();
        mislabeled["schema_version"] = unsupported;
        assert!(serde_json::from_value::<DurableEventEnvelope>(mislabeled).is_err());
    }

    let mut mislabeled = envelope;
    mislabeled.schema_version.minor = 0;
    assert!(serde_json::to_value(mislabeled).is_err());
}

#[test]
fn local_shell_scope_uses_the_pinned_snake_case_wire_names() {
    let envelope = event_envelope(DurableEvent::LocalShellStarted(LocalShellStartedPayload {
        turn_id: id!(TurnId, "wire-local-shell-turn"),
        command: "printf hello".to_owned(),
        scope: LocalShellScope::Workspace,
    }));
    let encoded = serde_json::to_value(&envelope).unwrap();
    assert_eq!(encoded["schema_version"], json!({"major": 1, "minor": 7}));
    assert_eq!(encoded["event"]["payload"]["scope"], "workspace");
    assert_eq!(
        serde_json::from_value::<DurableEventEnvelope>(encoded).unwrap(),
        envelope
    );
}

#[test]
fn all_canonical_durable_event_kinds_round_trip_without_aliases() {
    for (kind, event) in all_durable_events() {
        let encoded = serde_json::to_value(&event).unwrap();
        assert_eq!(encoded["kind"], kind);
        assert_eq!(
            serde_json::from_value::<DurableEvent>(encoded).unwrap(),
            event
        );
    }

    for rejected in ["turn_started", "TurnSucceeded", "ToolHandlerReturn"] {
        let value = json!({"kind": rejected, "payload": {}});
        assert!(serde_json::from_value::<DurableEvent>(value).is_err());
    }
}

#[test]
fn effect_outcome_vocabulary_is_exact() {
    for outcome in [
        EffectOutcome::Applied,
        EffectOutcome::Cancelled,
        EffectOutcome::TimedOut,
        EffectOutcome::Failed,
        EffectOutcome::OutcomeUnknown,
    ] {
        let encoded = serde_json::to_value(outcome).unwrap();
        assert!(matches!(encoded, Value::String(_)));
        assert!(serde_json::from_value::<EffectOutcome>(encoded).is_ok());
    }
    for rejected in ["Succeeded", "Denied", "applied"] {
        assert!(serde_json::from_value::<EffectOutcome>(json!(rejected)).is_err());
    }
}

#[test]
fn approval_denial_and_canonical_tool_outcomes_are_typed() {
    let approval = DurableEvent::ApprovalResolved(ApprovalResolvedPayload {
        approval_id: id!(ApprovalId, "approval-1"),
        attempt_id: id!(ModelAttemptId, "attempt-1"),
        tool_call_id: id!(ToolCallId, "call-1"),
        decision: ApprovalDecision::Deny,
        rejection_note: Some("Use the read-only command instead.".to_owned()),
    });
    let approval_json = serde_json::to_value(&approval).unwrap();
    assert_eq!(approval_json["payload"]["decision"], "Deny");
    assert_eq!(
        approval_json["payload"]["rejection_note"],
        "Use the read-only command instead."
    );
    assert_eq!(
        serde_json::from_value::<DurableEvent>(approval_json.clone()).unwrap(),
        approval
    );
    let mut missing_note = approval_json;
    missing_note["payload"]
        .as_object_mut()
        .unwrap()
        .remove("rejection_note");
    assert!(serde_json::from_value::<DurableEvent>(missing_note).is_err());

    let denied = DurableEvent::ToolOutcomeCommitted(ToolOutcomeCommittedPayload {
        attempt_id: id!(ModelAttemptId, "attempt-1"),
        tool_call_id: id!(ToolCallId, "call-1"),
        outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
            reason: ToolNotExecutedReason::ApprovalDenied,
        }),
    });
    let denied_json = serde_json::to_value(&denied).unwrap();
    assert_eq!(denied_json["payload"]["outcome"]["kind"], "NotExecuted");
    assert_eq!(
        denied_json["payload"]["outcome"]["payload"]["reason"],
        "ApprovalDenied"
    );
    assert_eq!(
        serde_json::from_value::<DurableEvent>(denied_json).unwrap(),
        denied
    );

    let applied = CanonicalToolOutcome::Effect(EffectToolOutcome {
        effect_id: id!(EffectId, "effect-1"),
        outcome: EffectOutcome::Applied,
        result: None,
    });
    let applied_json = serde_json::to_value(&applied).unwrap();
    assert_eq!(applied_json["kind"], "Effect");
    assert_eq!(applied_json["payload"]["outcome"], "Applied");
    assert_eq!(
        serde_json::from_value::<CanonicalToolOutcome>(applied_json).unwrap(),
        applied
    );
}

#[test]
fn ordered_effect_outcomes_have_one_versioned_canonical_shape() {
    assert_eq!(DURABLE_EVENT_SCHEMA_VERSION.major, 1);
    assert_eq!(DURABLE_EVENT_SCHEMA_VERSION.minor, 7);

    let ordered = CanonicalToolOutcome::Effects(
        EffectsToolOutcome::new(vec![
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: id!(EffectId, "effect-1"),
                outcome: EffectOutcome::Applied,
                result: None,
            }),
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: id!(EffectId, "effect-2"),
                reason: EffectNotExecutedReason::InterruptedBeforeStart,
            }),
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: id!(EffectId, "effect-3"),
                reason: EffectNotExecutedReason::InterruptedBeforeStart,
            }),
        ])
        .unwrap(),
    );
    let envelope = event_envelope(DurableEvent::ToolOutcomeCommitted(
        ToolOutcomeCommittedPayload {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            tool_call_id: id!(ToolCallId, "call-1"),
            outcome: ordered.clone(),
        },
    ));
    let encoded = serde_json::to_value(&envelope).unwrap();
    assert_eq!(encoded["schema_version"], json!({"major": 1, "minor": 7}));
    assert_eq!(
        encoded["event"]["payload"]["outcome"],
        json!({
            "kind": "Effects",
            "payload": {
                "effects": [
                    {
                        "kind": "Observed",
                        "payload": {
                            "effect_id": "effect-1",
                            "outcome": "Applied",
                            "result": null
                        }
                    },
                    {
                        "kind": "NotExecuted",
                        "payload": {
                            "effect_id": "effect-2",
                            "reason": "InterruptedBeforeStart"
                        }
                    },
                    {
                        "kind": "NotExecuted",
                        "payload": {
                            "effect_id": "effect-3",
                            "reason": "InterruptedBeforeStart"
                        }
                    }
                ]
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<DurableEventEnvelope>(encoded.clone()).unwrap(),
        envelope
    );

    let mut mislabeled = encoded.clone();
    mislabeled["schema_version"]["minor"] = json!(0);
    assert!(serde_json::from_value::<DurableEventEnvelope>(mislabeled.clone()).is_err());
    let mut future = encoded.clone();
    future["schema_version"]["minor"] = json!(8);
    assert!(serde_json::from_value::<DurableEventEnvelope>(future).is_err());
    let mut empty_wire = encoded.clone();
    empty_wire["event"]["payload"]["outcome"]["payload"]["effects"] = json!([]);
    assert!(serde_json::from_value::<DurableEventEnvelope>(empty_wire).is_err());
    let mut singleton_wire = encoded.clone();
    singleton_wire["event"]["payload"]["outcome"]["payload"]["effects"] = json!([
        {
            "kind": "Observed",
            "payload": {"effect_id": "effect-1", "outcome": "Applied"}
        }
    ]);
    assert!(serde_json::from_value::<DurableEventEnvelope>(singleton_wire).is_err());
    let mut duplicate_wire = encoded.clone();
    duplicate_wire["event"]["payload"]["outcome"]["payload"]["effects"][1]["payload"]["effect_id"] =
        json!("effect-1");
    assert!(serde_json::from_value::<DurableEventEnvelope>(duplicate_wire).is_err());
    let mut unknown_nested = encoded.clone();
    unknown_nested["event"]["payload"]["outcome"]["payload"]["effects"][0]["payload"]["ignored"] =
        json!(true);
    assert!(serde_json::from_value::<DurableEventEnvelope>(unknown_nested).is_err());
    let mut invalid_envelope = envelope.clone();
    invalid_envelope.schema_version.minor = 0;
    assert!(serde_json::to_value(invalid_envelope).is_err());

    assert!(EffectsToolOutcome::new(Vec::new()).is_err());
    assert!(
        EffectsToolOutcome::new(vec![EffectDisposition::Observed(EffectToolOutcome {
            effect_id: id!(EffectId, "only-effect"),
            outcome: EffectOutcome::Applied,
            result: None,
        })])
        .is_err()
    );
    assert!(
        EffectsToolOutcome::new(vec![
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: id!(EffectId, "duplicate-effect"),
                outcome: EffectOutcome::Applied,
                result: None,
            }),
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: id!(EffectId, "duplicate-effect"),
                reason: EffectNotExecutedReason::InterruptedBeforeStart,
            }),
        ])
        .is_err()
    );
    assert!(
        EffectsToolOutcome::new(vec![
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: id!(EffectId, "failed-first"),
                outcome: EffectOutcome::Failed,
                result: None,
            }),
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: id!(EffectId, "impossible-later-application"),
                outcome: EffectOutcome::Applied,
                result: None,
            }),
        ])
        .is_err()
    );
    assert!(
        EffectsToolOutcome::new(vec![
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: id!(EffectId, "applied-before-prior"),
                outcome: EffectOutcome::Applied,
                result: None,
            }),
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: id!(EffectId, "invalid-prior"),
                reason: EffectNotExecutedReason::PriorEffectDidNotApply,
            }),
        ])
        .is_err()
    );
    assert!(
        EffectsToolOutcome::new(vec![
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: id!(EffectId, "interrupted-first"),
                reason: EffectNotExecutedReason::InterruptedBeforeStart,
            }),
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: id!(EffectId, "mixed-prior"),
                reason: EffectNotExecutedReason::PriorEffectDidNotApply,
            }),
        ])
        .is_err()
    );

    let prior_after_failure = EffectsToolOutcome::new(vec![
        EffectDisposition::Observed(EffectToolOutcome {
            effect_id: id!(EffectId, "applied-effect"),
            outcome: EffectOutcome::Applied,
            result: None,
        }),
        EffectDisposition::Observed(EffectToolOutcome {
            effect_id: id!(EffectId, "failed-effect"),
            outcome: EffectOutcome::Failed,
            result: None,
        }),
        EffectDisposition::NotExecuted(EffectNotExecuted {
            effect_id: id!(EffectId, "skipped-effect"),
            reason: EffectNotExecutedReason::PriorEffectDidNotApply,
        }),
    ])
    .unwrap();
    assert_eq!(prior_after_failure.effects().len(), 3);

    let interrupted_single = event_envelope(DurableEvent::ToolOutcomeCommitted(
        ToolOutcomeCommittedPayload {
            attempt_id: id!(ModelAttemptId, "attempt-interrupted"),
            tool_call_id: id!(ToolCallId, "call-interrupted"),
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::InterruptedBeforeStart,
            }),
        },
    ));
    let interrupted_json = serde_json::to_value(&interrupted_single).unwrap();
    assert_eq!(
        interrupted_json["schema_version"],
        json!({"major": 1, "minor": 7})
    );
    assert_eq!(
        interrupted_json["event"]["payload"]["outcome"],
        json!({
            "kind": "NotExecuted",
            "payload": {"reason": "InterruptedBeforeStart"}
        })
    );
    let mut mislabeled_interrupted = interrupted_json.clone();
    mislabeled_interrupted["schema_version"]["minor"] = json!(0);
    assert!(serde_json::from_value::<DurableEventEnvelope>(mislabeled_interrupted).is_err());
    let mut invalid_interrupted = interrupted_single;
    invalid_interrupted.schema_version.minor = 0;
    assert!(serde_json::to_value(invalid_interrupted).is_err());
}

#[test]
fn failed_turn_reason_has_one_canonical_optional_shape() {
    let reasoned = TurnFailedPayload {
        reason: Some(TurnFailureReason::ToolFeedbackLimit { limit: 16 }),
    };
    let value = serde_json::to_value(reasoned).unwrap();
    assert_eq!(
        value,
        json!({"reason":{"kind":"tool_feedback_limit","payload":{"limit":16}}})
    );
    assert_eq!(
        serde_json::from_value::<TurnFailedPayload>(value).unwrap(),
        reasoned
    );
    assert_eq!(
        serde_json::to_value(TurnFailedPayload { reason: None }).unwrap(),
        json!({})
    );
}

#[test]
fn durable_event_envelope_requires_replay_and_digest_metadata() {
    let value = serde_json::to_value(event_envelope(DurableEvent::TurnStarted(
        TurnStartedPayload {},
    )))
    .unwrap();
    for field in [
        "schema_version",
        "event_id",
        "session_id",
        "turn_id",
        "sequence",
        "timestamp",
        "canonical_digest_input_version",
        "event",
    ] {
        let mut without = value.clone();
        without.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<DurableEventEnvelope>(without).is_err(),
            "missing {field} must fail"
        );
    }

    let mut without_source = value;
    without_source["timestamp"]
        .as_object_mut()
        .unwrap()
        .remove("source");
    assert!(serde_json::from_value::<DurableEventEnvelope>(without_source).is_err());
}

#[test]
fn identity_fields_reject_empty_or_whitespace_values() {
    assert!(CommandId::new("").is_err());
    assert!(EventId::new(" ").is_err());
    assert!(SessionId::new("\t").is_err());
    assert!(TurnId::new("\n").is_err());
    assert!(ModelAttemptId::new("").is_err());
    assert!(EffectId::new("").is_err());
    assert!(ToolCallId::new("").is_err());
    assert!(ApprovalId::new("").is_err());
    assert!(AssistantItemId::new("").is_err());
    assert!(WorkspaceMutationId::new("").is_err());
    assert!(WorkspaceId::new("").is_err());
    assert!(TimestampSource::new("").is_err());

    let mut event = serde_json::to_value(event_envelope(DurableEvent::TurnStarted(
        TurnStartedPayload {},
    )))
    .unwrap();
    event["event_id"] = json!("");
    assert!(serde_json::from_value::<DurableEventEnvelope>(event).is_err());
}

#[test]
fn attempt_owned_facts_require_attempt_identity() {
    for kind in [
        "ModelAttemptStarted",
        "AssistantItemCommitted",
        "ToolProposalRecorded",
        "ToolOutcomeCommitted",
    ] {
        let value = json!({"kind": kind, "payload": {}});
        assert!(
            serde_json::from_value::<DurableEvent>(value).is_err(),
            "{kind} without an attempt identity must fail"
        );
    }
}

#[test]
fn current_schema_rejects_unknown_fields_and_unsupported_versions() {
    let mut event = serde_json::to_value(event_envelope(DurableEvent::TurnStarted(
        TurnStartedPayload {},
    )))
    .unwrap();
    event["schema_version"]["major"] = json!(2);
    assert!(serde_json::from_value::<DurableEventEnvelope>(event).is_err());
}

#[test]
fn tool_results_enforce_content_and_size_at_the_wire_boundary() {
    assert!(
        ToolResult::text(
            "x".repeat(MAX_TOOL_RESULT_BYTES + 1),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .is_err()
    );
    assert!(
        ToolResult::json(
            "not json",
            ToolResultSensitivity::Public,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .is_err()
    );

    let result = ToolResult::json(
        r#"{"ok":true}"#,
        ToolResultSensitivity::Sensitive,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap();
    assert!(matches!(
        result.content(),
        ToolResultContent::Json(value) if value == r#"{"ok":true}"#
    ));
    let mut invalid_json = serde_json::to_value(&result).unwrap();
    invalid_json["content"]["value"] = json!("[");
    assert!(serde_json::from_value::<ToolResult>(invalid_json).is_err());
    let mut unknown = serde_json::to_value(&result).unwrap();
    unknown["content"]["ignored"] = json!(true);
    assert!(serde_json::from_value::<ToolResult>(unknown).is_err());

    let mut outcome = serde_json::to_value(EffectToolOutcome {
        effect_id: id!(EffectId, "result-effect"),
        outcome: EffectOutcome::Applied,
        result: None,
    })
    .unwrap();
    outcome.as_object_mut().unwrap().remove("result");
    assert!(serde_json::from_value::<EffectToolOutcome>(outcome).is_err());
}

#[test]
fn approval_rejection_feedback_is_typed_bounded_envelope_metadata() {
    let note = "Please also exclude refunded rows, and reject every negative quantity with ValueError, including on cancelled or refunded rows. Keep all other rows working. Add regression coverage for these requirements and rerun the tests.";
    assert_eq!(note.len(), 224);
    let feedback = ApprovalRejectionFeedback {
        source_session_id: id!(SessionId, "child-session"),
        source_turn_id: id!(TurnId, "child-turn"),
        source_attempt_id: id!(ModelAttemptId, "child-attempt"),
        source_tool_call_id: id!(ToolCallId, "child-call"),
        source_approval_id: id!(ApprovalId, "child-approval"),
        source_intent_digest:
            "sha256:84ff2d681c48b9b592775a68116eea4da15b93137e1c12e48aac06e30b1e5b67".to_owned(),
        note: note.to_owned(),
    };
    let result = ToolResult::text(
        "child summary remains untrusted",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_approval_rejection_feedback(vec![feedback.clone()])
    .unwrap();

    assert_eq!(result.content().as_str(), "child summary remains untrusted");
    assert_eq!(
        result.approval_rejection_feedback(),
        std::slice::from_ref(&feedback)
    );
    assert_eq!(
        result.injection_boundary(),
        ToolResultInjectionBoundary::UntrustedExternal
    );
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["approval_rejection_feedback"][0]["note"], note);
    assert_eq!(
        serde_json::from_value::<ToolResult>(wire.clone()).unwrap(),
        result
    );

    let provider_result = result.without_approval_rejection_feedback();
    assert!(provider_result.approval_rejection_feedback().is_empty());
    assert!(
        serde_json::to_value(provider_result)
            .unwrap()
            .get("approval_rejection_feedback")
            .is_none()
    );

    let durable = event_envelope(DurableEvent::ToolOutcomeCommitted(
        ToolOutcomeCommittedPayload {
            attempt_id: id!(ModelAttemptId, "parent-attempt"),
            tool_call_id: id!(ToolCallId, "parent-call"),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: id!(EffectId, "parent-effect"),
                outcome: EffectOutcome::Applied,
                result: Some(result.clone()),
            }),
        },
    ));
    let durable_wire = serde_json::to_value(&durable).unwrap();
    assert_eq!(
        durable_wire["schema_version"],
        json!({"major": 1, "minor": 7})
    );
    assert_eq!(
        durable_wire["event"]["payload"]["outcome"]["payload"]["result"]["approval_rejection_feedback"]
            [0]["note"],
        note
    );
    assert_eq!(
        serde_json::from_value::<DurableEventEnvelope>(durable_wire).unwrap(),
        durable
    );

    let mut blank_note = feedback.clone();
    blank_note.note = " \n".to_owned();
    assert!(matches!(
        ToolResult::text(
            "summary",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
        .with_approval_rejection_feedback(vec![blank_note]),
        Err(codepursuit_protocol::InvalidToolResult::InvalidApprovalRejectionFeedback)
    ));

    let oversized = ApprovalRejectionFeedback {
        note: "x".repeat(MAX_TOOL_RESULT_BYTES + 1),
        ..feedback
    };
    assert!(matches!(
        ToolResult::text(
            "summary",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
        .with_approval_rejection_feedback(vec![oversized]),
        Err(codepursuit_protocol::InvalidToolResult::ApprovalRejectionNoteTooLarge { .. })
    ));
}

#[test]
fn tool_output_references_round_trip_and_keep_one_entry_per_stream() {
    let result = ToolResult::text(
        "summary",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .unwrap()
    .with_output_references(vec![
        ToolOutputReference {
            stream: ToolOutputStream::Stdout,
            digest: "a".repeat(64),
            stored_bytes: 128,
            head_bytes: 64,
            unavailable_bytes: 256,
        },
        ToolOutputReference {
            stream: ToolOutputStream::Stderr,
            digest: "b".repeat(64),
            stored_bytes: 256,
            head_bytes: 128,
            unavailable_bytes: 512,
        },
    ])
    .unwrap();
    let wire = serde_json::to_value(&result).unwrap();
    let decoded: ToolResult = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, result);

    let duplicate = ToolResult::text(
        "summary",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .unwrap()
    .with_output_references(vec![
        ToolOutputReference {
            stream: ToolOutputStream::Stdout,
            digest: "a".repeat(64),
            stored_bytes: 1,
            head_bytes: 1,
            unavailable_bytes: 0,
        },
        ToolOutputReference {
            stream: ToolOutputStream::Stdout,
            digest: "b".repeat(64),
            stored_bytes: 1,
            head_bytes: 1,
            unavailable_bytes: 0,
        },
    ]);
    assert!(matches!(
        duplicate,
        Err(codepursuit_protocol::InvalidToolResult::DuplicateOutputStream)
    ));
}

#[test]
fn tool_image_references_are_bounded_and_round_trip_with_tool_result() {
    use codepursuit_protocol::{
        MAX_TOOL_IMAGE_BYTES, MAX_TOOL_IMAGE_REFERENCES, ToolImageReference,
    };

    let reference = ToolImageReference {
        digest: "a".repeat(64),
        size_bytes: 128,
        media_type: "image/png".to_owned(),
    };
    let result = ToolResult::text(
        "screenshot captured",
        ToolResultSensitivity::Sensitive,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_image_references(vec![reference.clone()])
    .unwrap();
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["image_references"][0]["digest"], reference.digest);
    assert_eq!(serde_json::from_value::<ToolResult>(wire).unwrap(), result);
    assert_eq!(result.sensitivity(), ToolResultSensitivity::Sensitive);
    assert_eq!(
        result.injection_boundary(),
        ToolResultInjectionBoundary::UntrustedExternal
    );

    let mut old_wire = serde_json::to_value(&result).unwrap();
    old_wire.as_object_mut().unwrap().remove("image_references");
    let old_result = serde_json::from_value::<ToolResult>(old_wire).unwrap();
    assert!(old_result.image_references().is_empty());

    let too_large = ToolImageReference {
        size_bytes: MAX_TOOL_IMAGE_BYTES as u64 + 1,
        ..reference.clone()
    };
    assert!(matches!(
        ToolResult::text(
            "result",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_image_references(vec![too_large]),
        Err(codepursuit_protocol::InvalidToolResult::InvalidImageReference)
    ));
    assert!(matches!(
        ToolResult::text(
            "result",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_image_references(vec![reference; MAX_TOOL_IMAGE_REFERENCES + 1]),
        Err(codepursuit_protocol::InvalidToolResult::TooManyImageReferences)
    ));
}

fn web_source_reference() -> WebSourceReference {
    WebSourceReference {
        digest: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
        size_bytes: 128,
        source: WebSourceMetadata {
            url: "https://example.test/%E9%A1%B5?format=raw&version=1".to_owned(),
            http_status: 200,
            mime: "text/html; Charset=UTF-8".to_owned(),
            retrieved_at_unix_ms: 1_800_000_123_456,
            representation: WebSourceRepresentation::HtmlText,
        },
    }
}

fn web_source_wire() -> Value {
    json!({
        "sensitivity": "Public",
        "injection_boundary": "UntrustedExternal",
        "content": {"kind": "Text", "value": "preview"},
        "web_source": {
            "digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "size_bytes": 128,
            "source": {
                "url": "https://example.test/%E9%A1%B5?format=raw&version=1",
                "http_status": 200,
                "mime": "text/html; Charset=UTF-8",
                "retrieved_at_unix_ms": 1_800_000_123_456_u64,
                "representation": "html_text"
            }
        }
    })
}

#[test]
fn web_source_has_the_frozen_durable_wire_shape() {
    let source = web_source_reference();
    let result = ToolResult::text(
        "preview",
        ToolResultSensitivity::Public,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_web_source(Some(source.clone()))
    .unwrap();
    assert_eq!(result.web_source(), Some(&source));
    assert_eq!(result.clone().web_source(), Some(&source));
    assert_eq!(serde_json::to_value(&result).unwrap(), web_source_wire());

    let event = event_envelope(DurableEvent::EffectOutcomeRecorded(
        EffectOutcomeRecordedPayload {
            attempt_id: id!(ModelAttemptId, "web-attempt"),
            tool_call_id: id!(ToolCallId, "web-call"),
            effect_id: id!(EffectId, "web-effect"),
            outcome: EffectOutcome::Applied,
            result: Some(result),
        },
    ));
    let encoded = serde_json::to_value(&event).unwrap();
    assert_eq!(encoded["schema_version"], json!({"major": 1, "minor": 7}));
    assert_eq!(encoded["event"]["payload"]["result"], web_source_wire());
    assert_eq!(
        serde_json::from_value::<DurableEventEnvelope>(encoded).unwrap(),
        event
    );

    let independent_wire = r#"{
        "sensitivity": "Public",
        "injection_boundary": "UntrustedExternal",
        "content": {"kind": "Text", "value": "empty page"},
        "web_source": {
            "digest": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "size_bytes": 0,
            "source": {
                "url": "https://example.test/empty?A=1",
                "http_status": 204,
                "mime": "text/plain; charset=UTF-8",
                "retrieved_at_unix_ms": 42,
                "representation": "utf8_text"
            }
        }
    }"#;
    let decoded: ToolResult = serde_json::from_str(independent_wire).unwrap();
    assert_eq!(
        decoded.web_source(),
        Some(&WebSourceReference {
            digest: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned(),
            size_bytes: 0,
            source: WebSourceMetadata {
                url: "https://example.test/empty?A=1".to_owned(),
                http_status: 204,
                mime: "text/plain; charset=UTF-8".to_owned(),
                retrieved_at_unix_ms: 42,
                representation: WebSourceRepresentation::Utf8Text,
            },
        })
    );
}

#[test]
fn absent_web_source_is_canonical_and_can_be_cleared() {
    let wire = json!({
        "sensitivity": "Workspace",
        "injection_boundary": "ToolOutput",
        "content": {"kind": "Json", "value": "{\"ok\":true}"}
    });
    let decoded: ToolResult = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(decoded.web_source(), None);
    assert_eq!(serde_json::to_value(&decoded).unwrap(), wire);
    let mut explicit_null = wire.clone();
    explicit_null["web_source"] = Value::Null;
    let decoded_null: ToolResult = serde_json::from_value(explicit_null).unwrap();
    assert_eq!(serde_json::to_value(decoded_null).unwrap(), wire);

    let cleared = ToolResult::json(
        "{}",
        ToolResultSensitivity::Public,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_web_source(Some(web_source_reference()))
    .unwrap()
    .with_web_source(None)
    .unwrap();
    assert_eq!(cleared.web_source(), None);
    assert!(
        serde_json::to_value(cleared)
            .unwrap()
            .get("web_source")
            .is_none()
    );
    assert!(decoded.with_web_source(None).is_ok());
}

#[test]
fn web_source_reference_validation_rejects_bad_wire_metadata() {
    let valid_wire = web_source_wire();
    let cases = [
        ("short digest", "digest", json!("a".repeat(63))),
        ("long digest", "digest", json!("a".repeat(65))),
        ("uppercase digest", "digest", json!("A".repeat(64))),
        ("nonhex digest", "digest", json!("g".repeat(64))),
        (
            "prefixed digest",
            "digest",
            json!(format!("sha256:{}", "a".repeat(64))),
        ),
        (
            "oversized body",
            "size_bytes",
            json!(64_u64 * 1024 * 1024 + 1),
        ),
        ("empty URL", "source.url", json!("")),
        (
            "URL over byte limit",
            "source.url",
            json!(format!("{}é", "a".repeat(8191))),
        ),
        (
            "URL with CR",
            "source.url",
            json!("https://example.test/\r"),
        ),
        (
            "URL with LF",
            "source.url",
            json!("https://example.test/\n"),
        ),
        ("status below 200", "source.http_status", json!(199)),
        ("status above 299", "source.http_status", json!(300)),
        ("empty MIME", "source.mime", json!("")),
        (
            "MIME over byte limit",
            "source.mime",
            json!(format!("{}é", "a".repeat(511))),
        ),
        ("MIME with CR", "source.mime", json!("text/plain\r")),
        ("MIME with LF", "source.mime", json!("text/plain\n")),
    ];
    for (description, field, value) in cases {
        let mut wire = valid_wire.clone();
        if let Some(field) = field.strip_prefix("source.") {
            wire["web_source"]["source"][field] = value;
        } else {
            wire["web_source"][field] = value;
        }
        let error = serde_json::from_value::<ToolResult>(wire).unwrap_err();
        assert!(
            error.to_string().contains("invalid web source reference"),
            "{description}: {error}"
        );
    }

    let mut at_limits = valid_wire.clone();
    at_limits["web_source"]["size_bytes"] = json!(64_u64 * 1024 * 1024);
    at_limits["web_source"]["source"]["url"] = json!(format!("https://{}", "a".repeat(8184)));
    at_limits["web_source"]["source"]["http_status"] = json!(299);
    at_limits["web_source"]["source"]["mime"] = json!(format!("text/{}", "a".repeat(507)));
    at_limits["web_source"]["source"]["retrieved_at_unix_ms"] = json!(u64::MAX);
    assert!(serde_json::from_value::<ToolResult>(at_limits).is_ok());

    let mut invalid = web_source_reference();
    invalid.size_bytes = 64_u64 * 1024 * 1024 + 1;
    assert!(matches!(
        ToolResult::text(
            "preview",
            ToolResultSensitivity::Public,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
        .with_web_source(Some(invalid)),
        Err(codepursuit_protocol::InvalidToolResult::InvalidWebSourceReference)
    ));

    let mut unknown_metadata = valid_wire.clone();
    unknown_metadata["web_source"]["source"]["extra"] = json!(true);
    assert!(serde_json::from_value::<ToolResult>(unknown_metadata).is_err());
    let mut unknown_reference = valid_wire.clone();
    unknown_reference["web_source"]["extra"] = json!(true);
    assert!(serde_json::from_value::<ToolResult>(unknown_reference).is_err());
    let mut unknown_representation = valid_wire;
    unknown_representation["web_source"]["source"]["representation"] = json!("HTMLText");
    assert!(serde_json::from_value::<ToolResult>(unknown_representation).is_err());
}

#[test]
fn web_source_requires_a_public_untrusted_result() {
    for (sensitivity, boundary) in [
        (
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        ),
        (
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::UntrustedExternal,
        ),
        (
            ToolResultSensitivity::Public,
            ToolResultInjectionBoundary::ToolOutput,
        ),
    ] {
        let result = ToolResult::text("preview", sensitivity, boundary).unwrap();
        assert!(matches!(
            result.with_web_source(Some(web_source_reference())),
            Err(codepursuit_protocol::InvalidToolResult::InvalidWebSourceBoundary)
        ));
    }

    for (field, value) in [
        ("sensitivity", "Workspace"),
        ("injection_boundary", "ToolOutput"),
    ] {
        let mut wire = web_source_wire();
        wire[field] = json!(value);
        let error = serde_json::from_value::<ToolResult>(wire).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("must be Public and UntrustedExternal")
        );
    }
}

fn mcp_result_reference() -> McpResultReference {
    McpResultReference {
        digest: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
        size_bytes: MAX_TOOL_RESULT_BYTES as u64 + 1,
        source: McpResultMetadata {
            server_id: "server-1".to_owned(),
            tool_name: "search".to_owned(),
            resources: vec![
                "mcp:server-1:search".to_owned(),
                "mcp-header-map-sha256:abc".to_owned(),
            ],
            egress_destinations: vec!["https://example.test/mcp".to_owned()],
            representation: McpResultRepresentation::StructuredJson,
        },
    }
}

#[test]
fn mcp_result_reference_round_trips_in_terminal_events_with_original_sensitivity() {
    let reference = mcp_result_reference();
    for sensitivity in [
        ToolResultSensitivity::Public,
        ToolResultSensitivity::Workspace,
        ToolResultSensitivity::Sensitive,
    ] {
        let result = ToolResult::text(
            "preview",
            sensitivity,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
        .with_mcp_result(Some(reference.clone()))
        .unwrap();
        assert_eq!(result.mcp_result(), Some(&reference));
        let wire = serde_json::to_value(&result).unwrap();
        assert_eq!(
            wire["mcp_result"],
            json!({
                "digest": reference.digest.as_str(),
                "size_bytes": MAX_TOOL_RESULT_BYTES + 1,
                "source": {
                    "server_id": "server-1",
                    "tool_name": "search",
                    "resources": ["mcp:server-1:search", "mcp-header-map-sha256:abc"],
                    "egress_destinations": ["https://example.test/mcp"],
                    "representation": "structured_json"
                }
            })
        );
        assert_eq!(serde_json::from_value::<ToolResult>(wire).unwrap(), result);

        for outcome in [EffectOutcome::Applied, EffectOutcome::Failed] {
            let event = event_envelope(DurableEvent::EffectOutcomeRecorded(
                EffectOutcomeRecordedPayload {
                    attempt_id: id!(ModelAttemptId, "mcp-attempt"),
                    tool_call_id: id!(ToolCallId, "mcp-call"),
                    effect_id: id!(EffectId, "mcp-effect"),
                    outcome,
                    result: Some(result.clone()),
                },
            ));
            let wire = serde_json::to_value(&event).unwrap();
            assert_eq!(wire["schema_version"], json!({"major": 1, "minor": 7}));
            assert_eq!(
                serde_json::from_value::<DurableEventEnvelope>(wire).unwrap(),
                event
            );
        }
    }
}

#[test]
fn mcp_result_reference_validation_is_enforced_on_construction_and_deserialization() {
    let result = ToolResult::text(
        "preview",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap();
    let wire = serde_json::to_value(
        result
            .clone()
            .with_mcp_result(Some(mcp_result_reference()))
            .unwrap(),
    )
    .unwrap();

    for (field, value) in [
        ("digest", json!("ABC")),
        ("size_bytes", json!(MAX_TOOL_RESULT_BYTES)),
        ("size_bytes", json!(64_u64 * 1024 * 1024 + 1)),
        ("source.server_id", json!("  ")),
        ("source.tool_name", json!("")),
        ("source.resources", json!(["valid", " "])),
        ("source.egress_destinations", json!([""])),
    ] {
        let mut invalid = wire.clone();
        if let Some(field) = field.strip_prefix("source.") {
            invalid["mcp_result"]["source"][field] = value;
        } else {
            invalid["mcp_result"][field] = value;
        }
        assert!(
            serde_json::from_value::<ToolResult>(invalid).is_err(),
            "{field}"
        );
    }
    for path in ["source", "reference"] {
        let mut invalid = wire.clone();
        if path == "source" {
            invalid["mcp_result"]["source"]["extra"] = json!(true);
        } else {
            invalid["mcp_result"]["extra"] = json!(true);
        }
        assert!(serde_json::from_value::<ToolResult>(invalid).is_err());
    }
    let mut invalid_representation = wire.clone();
    invalid_representation["mcp_result"]["source"]["representation"] = json!("json");
    assert!(serde_json::from_value::<ToolResult>(invalid_representation).is_err());

    let mut invalid_reference = mcp_result_reference();
    invalid_reference.digest = "g".repeat(64);
    assert!(matches!(
        result.clone().with_mcp_result(Some(invalid_reference)),
        Err(codepursuit_protocol::InvalidToolResult::InvalidMcpResultReference)
    ));
    let mut wrong_boundary = wire.clone();
    wrong_boundary["injection_boundary"] = json!("ToolOutput");
    assert!(serde_json::from_value::<ToolResult>(wrong_boundary).is_err());
    assert!(matches!(
        ToolResult::text(
            "preview",
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_mcp_result(Some(mcp_result_reference())),
        Err(codepursuit_protocol::InvalidToolResult::InvalidMcpResultBoundary)
    ));

    let without_reference = result.clone().with_mcp_result(None).unwrap();
    assert_eq!(without_reference.mcp_result(), None);
    let mut explicit_null = serde_json::to_value(&without_reference).unwrap();
    explicit_null["mcp_result"] = Value::Null;
    assert_eq!(
        serde_json::from_value::<ToolResult>(explicit_null).unwrap(),
        result
    );

    let mut utf8_reference = mcp_result_reference();
    utf8_reference.source.representation = McpResultRepresentation::Utf8Text;
    utf8_reference.source.resources.clear();
    utf8_reference.source.egress_destinations.clear();
    let utf8 = result.with_mcp_result(Some(utf8_reference)).unwrap();
    assert_eq!(
        serde_json::to_value(utf8).unwrap()["mcp_result"]["source"]["representation"],
        "utf8_text"
    );
}
