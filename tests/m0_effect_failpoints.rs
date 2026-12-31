use codepursuit_core::{
    AuthorizationDecision, EffectRecovery, MANAGED_MUTATION_OPERATION_NAME_V1, ProviderTerminal,
    RuntimeDriver, RuntimeProgress, SemanticLedgerEntry, SessionState, ToolEffectPhase,
    TurnTerminalState,
};
use codepursuit_protocol::{
    ApprovalDecision, AssistantItemId, CanonicalToolOutcome, EffectId, EffectOutcome,
    EffectToolOutcome, ModelAttemptId, SessionId, TimestampSource, ToolCallId, TurnId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeEffectExecutor, FakeJournal, FakeToolPlanner,
    FixtureProvider, FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest,
    JournalFailpoint, RecordingAuthorizer, ScriptedApproval,
};

fn typed_id<T>(
    value: String,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value).unwrap()
}

fn journal(prefix: &str) -> FakeJournal {
    FakeJournal::new(
        SessionState::new(typed_id(format!("{prefix}-session"), SessionId::new)),
        DeterministicClock::new(
            5_000,
            1,
            typed_id(format!("{prefix}-clock"), TimestampSource::new),
        )
        .unwrap(),
        DeterministicIds::new(format!("{prefix}-journal")).unwrap(),
    )
}

fn ids(prefix: &str) -> (ModelAttemptId, ModelAttemptId, ToolCallId, EffectId) {
    (
        typed_id(format!("{prefix}-attempt-1"), ModelAttemptId::new),
        typed_id(format!("{prefix}-attempt-2"), ModelAttemptId::new),
        typed_id(format!("{prefix}-call"), ToolCallId::new),
        typed_id(format!("{prefix}-effect"), EffectId::new),
    )
}

fn start_events(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
) -> Vec<FixtureProviderEvent> {
    vec![
        FixtureProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            name: "remote_mutation".to_owned(),
        },
        FixtureProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: "{\"target\":".to_owned(),
        },
        FixtureProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: "\"fixture\"}".to_owned(),
        },
        FixtureProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            arguments: "{\"target\":\"fixture\"}".to_owned(),
        },
        FixtureProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: vec![tool_call_id.clone()],
        },
        FixtureProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        FixtureProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]
}

fn provider(prefix: &str, include_continuation: bool) -> FixtureProvider {
    let (attempt_1, attempt_2, tool_call_id, _) = ids(prefix);
    let mut exchanges = vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_1.clone(),
        },
        events: start_events(&attempt_1, &tool_call_id),
    }];
    if include_continuation {
        exchanges.push(FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: attempt_2.clone(),
            },
            events: vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: typed_id(
                        format!("{prefix}-assistant"),
                        AssistantItemId::new,
                    ),
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: typed_id(
                        format!("{prefix}-assistant"),
                        AssistantItemId::new,
                    ),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_ids: vec![typed_id(
                        format!("{prefix}-assistant"),
                        AssistantItemId::new,
                    )],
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
        });
    }
    FixtureProvider::new(exchanges)
}

fn planner(prefix: &str) -> FakeToolPlanner {
    let (_, _, _, effect_id) = ids(prefix);
    FakeToolPlanner::single(
        "remote_mutation",
        "{\"target\":\"fixture\"}",
        vec!["remote:fixture".to_owned()],
        vec!["fixture.invalid".to_owned()],
        effect_id,
        EffectRecovery::ManualRecovery,
    )
}

#[test]
fn managed_effect_hands_off_prepared_and_recovers_without_dispatch() {
    let prefix = "managed-handoff";
    let (attempt_id, _, tool_call_id, effect_id) = ids(prefix);
    let mut events = start_events(&attempt_id, &tool_call_id);
    let FixtureProviderEvent::ToolCallStarted { name, .. } = &mut events[0] else {
        unreachable!()
    };
    *name = MANAGED_MUTATION_OPERATION_NAME_V1.to_owned();
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }]);
    let mut journal = journal(prefix);
    let mut planner = FakeToolPlanner::single(
        MANAGED_MUTATION_OPERATION_NAME_V1,
        r#"{"target":"fixture"}"#,
        vec!["workspace:fixture:managed-write".to_owned()],
        Vec::new(),
        effect_id,
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();
    let expected = RuntimeProgress::ManagedEffectPrepared {
        attempt_id,
        tool_call_id,
    };

    let mut driver = RuntimeDriver::default();
    assert_eq!(
        driver
            .run_turn_until_blocked(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "write fixture",
            )
            .unwrap(),
        expected
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(
        journal.projection().current_attempt().unwrap().tool_calls()[0]
            .effect()
            .unwrap()
            .phase(),
        ToolEffectPhase::Prepared
    );
    assert_eq!(
        driver
            .recover_turn_until_blocked(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
            )
            .unwrap(),
        expected
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(provider.transcript().len(), 1);
}

#[test]
fn prepare_and_start_publish_failures_never_dispatch_the_effect() {
    for (index, failpoint) in [
        JournalFailpoint::BeforeEffectPreparePublish,
        JournalFailpoint::BeforeEffectStartPublish,
    ]
    .into_iter()
    .enumerate()
    {
        let prefix = format!("barrier-{index}");
        let mut journal = journal(&prefix);
        journal.arm_failpoint(failpoint);
        let mut provider = provider(
            &prefix,
            failpoint == JournalFailpoint::BeforeEffectPreparePublish,
        );
        let mut planner = planner(&prefix);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
        let mut runtime_ids = DeterministicIds::new(&prefix).unwrap();

        assert!(
            RuntimeDriver::default()
                .run_turn(
                    &mut journal,
                    &mut provider,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut executor,
                    &mut runtime_ids,
                    typed_id(format!("{prefix}-turn"), TurnId::new),
                    "run remote effect",
                )
                .is_err()
        );
        assert_eq!(executor.call_count(), 0);
        let effect = journal.projection().current_attempt().unwrap().tool_calls()[0].effect();
        match failpoint {
            JournalFailpoint::BeforeEffectPreparePublish => assert!(effect.is_none()),
            JournalFailpoint::BeforeEffectStartPublish => {
                assert_eq!(effect.unwrap().phase(), ToolEffectPhase::Prepared)
            }
            _ => unreachable!(),
        }
        if failpoint == JournalFailpoint::BeforeEffectPreparePublish {
            assert_eq!(
                RuntimeDriver::default()
                    .recover_turn(
                        &mut journal,
                        &mut provider,
                        &mut planner,
                        &mut authorizer,
                        &mut approval,
                        &mut executor,
                        &mut runtime_ids,
                    )
                    .unwrap(),
                TurnTerminalState::Committed
            );
            assert_eq!(approval.observed().len(), 1);
            assert_eq!(executor.call_count(), 1);
        }
    }
}

#[test]
fn handler_return_publish_failure_recovers_unknown_without_redispatch_or_continuation() {
    let prefix = "unknown";
    let mut journal = journal(prefix);
    journal.arm_failpoint(JournalFailpoint::BeforeEffectOutcomePublish);
    let mut provider = provider(prefix, false);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "lost handler return");
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();

    assert!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "run remote effect",
            )
            .is_err()
    );
    assert_eq!(executor.call_count(), 1);
    assert_eq!(provider.transcript().len(), 1);
    assert_eq!(
        journal.projection().current_attempt().unwrap().tool_calls()[0]
            .effect()
            .unwrap()
            .phase(),
        ToolEffectPhase::Started
    );

    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
            )
            .unwrap(),
        TurnTerminalState::RecoveryRequired
    );
    assert_eq!(executor.call_count(), 1);
    assert_eq!(provider.transcript().len(), 1);
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert_eq!(
        call.effect().unwrap().phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::OutcomeUnknown)
    );
    assert_eq!(
        call.committed_outcome(),
        Some(&CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: ids(prefix).3,
            outcome: EffectOutcome::OutcomeUnknown,
            result: None,
        }))
    );
    let stopped_state = journal.projection().clone();
    assert!(
        RuntimeDriver::default()
            .start_turn_step(
                &mut journal,
                &mut runtime_ids,
                typed_id(format!("{prefix}-next-turn"), TurnId::new),
                "continue",
            )
            .is_err()
    );
    assert_eq!(*journal.projection(), stopped_state);
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());
}

#[test]
fn denied_note_survives_the_approval_to_outcome_crash_gap_without_reasking() {
    let prefix = "deny-note-gap";
    let note = "Use the read-only command and explain the changed path.";
    let mut journal = journal(prefix);
    journal.arm_failpoint(JournalFailpoint::BeforeToolOutcomePublish);
    let mut provider = provider(prefix, true);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval =
        ScriptedApproval::new(ApprovalDecision::Deny).with_rejection_note(note.to_owned());
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();

    assert!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "inspect the workspace",
            )
            .is_err()
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(provider.transcript().len(), 1);
    assert_eq!(approval.observed().len(), 1);
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert_eq!(
        call.approval().unwrap().decision(),
        Some(ApprovalDecision::Deny)
    );
    assert_eq!(call.approval().unwrap().rejection_note(), Some(note));
    assert!(call.committed_outcome().is_none());
    assert!(journal.ledger().iter().any(|entry| {
        matches!(
            entry,
            SemanticLedgerEntry::ApprovalResolved {
                decision: ApprovalDecision::Deny,
                rejection_note: Some(observed),
                ..
            } if observed == note
        )
    }));
    let replay = journal.replay().unwrap();
    assert_eq!(replay.projection, *journal.projection());
    assert_eq!(replay.ledger, journal.ledger());

    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(approval.observed().len(), 1);
    assert_eq!(executor.call_count(), 0);
    assert_eq!(provider.transcript().len(), 2);
    let call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(call.approval().unwrap().rejection_note(), Some(note));
    assert_eq!(
        call.committed_outcome(),
        Some(&CanonicalToolOutcome::NotExecuted(
            codepursuit_protocol::NotExecutedToolOutcome {
                reason: codepursuit_protocol::ToolNotExecutedReason::ApprovalDenied,
            }
        ))
    );
    let replay = journal.replay().unwrap();
    assert_eq!(replay.projection, *journal.projection());
    assert_eq!(replay.ledger, journal.ledger());
}

#[test]
fn tool_outcome_publish_failure_recovers_from_durable_outcome_without_redispatch() {
    let prefix = "tool-outcome";
    let mut journal = journal(prefix);
    journal.arm_failpoint(JournalFailpoint::BeforeToolOutcomePublish);
    let mut provider = provider(prefix, true);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "durable outcome");
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();

    assert!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "run remote effect",
            )
            .is_err()
    );
    assert_eq!(executor.call_count(), 1);
    assert_eq!(provider.transcript().len(), 1);
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert_eq!(
        call.effect().unwrap().phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
    );
    assert!(call.committed_outcome().is_none());

    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(executor.call_count(), 1);
    assert_eq!(provider.transcript().len(), 2);
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());
}

#[test]
fn failed_continuation_dispatch_fails_the_turn_and_is_never_automatically_resent() {
    let prefix = "continuation";
    let (_, attempt_2, _, _) = ids(prefix);
    let mut provider = provider(prefix, true);
    provider.fail_once_on(FixtureProviderRequest::Continue {
        attempt_id: attempt_2.clone(),
    });
    let mut journal = journal(prefix);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "committed outcome");
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "run remote effect",
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert_eq!(executor.call_count(), 1);
    assert_eq!(provider.transcript().len(), 1);
    assert_eq!(
        journal.projection().current_attempt().unwrap().id(),
        &attempt_2
    );

    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert_eq!(executor.call_count(), 1);
    assert_eq!(provider.transcript().len(), 1);
}
