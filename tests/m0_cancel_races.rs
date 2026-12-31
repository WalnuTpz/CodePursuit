use codepursuit_core::{
    AuthorizationDecision, EffectRecovery, IdempotencyKey, PlannedEffect, RuntimeDriver,
    RuntimeDriverError, SessionState, ToolEffectPhase, TurnLifecycle, TurnTerminalState,
};
use codepursuit_protocol::{
    ApprovalDecision, CanonicalToolOutcome, DURABLE_EVENT_SCHEMA_VERSION, EffectDisposition,
    EffectId, EffectNotExecuted, EffectNotExecutedReason, EffectOutcome, EffectToolOutcome,
    EffectsToolOutcome, ModelAttemptId, NotExecutedToolOutcome, SessionId, TimestampSource,
    ToolCallId, ToolNotExecutedReason, ToolResult, ToolResultInjectionBoundary,
    ToolResultSensitivity, TurnId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeEffectExecutor, FakeEffectStep, FakeJournal,
    FakeToolPlanner, FixtureProvider, FixtureProviderEvent, FixtureProviderExchange,
    FixtureProviderRequest, JournalFailpoint, RecordingAuthorizer, ScriptedApproval,
};

fn typed_id<T>(
    value: String,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value).unwrap()
}

fn initial(prefix: &str) -> SessionState {
    SessionState::new(typed_id(format!("{prefix}-session"), SessionId::new))
}

fn journal(prefix: &str) -> FakeJournal {
    FakeJournal::new(
        initial(prefix),
        DeterministicClock::new(
            30_000,
            1,
            typed_id(format!("{prefix}-clock"), TimestampSource::new),
        )
        .unwrap(),
        DeterministicIds::new(format!("{prefix}-journal")).unwrap(),
    )
}

fn ids(prefix: &str) -> (ModelAttemptId, ToolCallId, EffectId) {
    (
        typed_id(format!("{prefix}-attempt-1"), ModelAttemptId::new),
        typed_id(format!("{prefix}-call"), ToolCallId::new),
        typed_id(format!("{prefix}-effect"), EffectId::new),
    )
}

fn tool_provider(prefix: &str) -> FixtureProvider {
    let (attempt_id, tool_call_id, _) = ids(prefix);
    FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: "remote_mutation".to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: "{\"target\":\"fixture\"}".to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: "{\"target\":\"fixture\"}".to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id,
                terminal: codepursuit_core::ProviderTerminal::completed(),
            },
        ],
    }])
}

fn planner(prefix: &str) -> FakeToolPlanner {
    planner_with_recovery(prefix, EffectRecovery::ManualRecovery)
}

fn planner_with_recovery(prefix: &str, recovery: EffectRecovery) -> FakeToolPlanner {
    FakeToolPlanner::single(
        "remote_mutation",
        "{\"target\":\"fixture\"}",
        vec!["remote:fixture".to_owned()],
        vec!["fixture.invalid".to_owned()],
        ids(prefix).2,
        recovery,
    )
}

fn ordered_effects(prefix: &str) -> Vec<PlannedEffect> {
    (1..=3)
        .map(|ordinal| {
            PlannedEffect::new(
                typed_id(format!("{prefix}-effect-{ordinal}"), EffectId::new),
                EffectRecovery::ManualRecovery,
            )
        })
        .collect()
}

fn ordered_planner(prefix: &str) -> FakeToolPlanner {
    FakeToolPlanner::ordered(
        "remote_mutation",
        "{\"target\":\"fixture\"}",
        vec!["remote:fixture".to_owned()],
        vec!["fixture.invalid".to_owned()],
        ordered_effects(prefix),
    )
}

fn ordered_outcome(
    prefix: &str,
    first: EffectOutcome,
    second: EffectOutcome,
    results: [Option<&str>; 2],
    remainder_reason: EffectNotExecutedReason,
) -> CanonicalToolOutcome {
    let effects = ordered_effects(prefix);
    CanonicalToolOutcome::Effects(
        EffectsToolOutcome::new(vec![
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: effects[0].effect_id().clone(),
                outcome: first,
                result: results[0].map(|text| {
                    ToolResult::text(
                        text,
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap()
                }),
            }),
            EffectDisposition::Observed(EffectToolOutcome {
                effect_id: effects[1].effect_id().clone(),
                outcome: second,
                result: results[1].map(|text| {
                    ToolResult::text(
                        text,
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap()
                }),
            }),
            EffectDisposition::NotExecuted(EffectNotExecuted {
                effect_id: effects[2].effect_id().clone(),
                reason: remainder_reason,
            }),
        ])
        .unwrap(),
    )
}

fn ordered_interrupted_before_start(prefix: &str) -> CanonicalToolOutcome {
    CanonicalToolOutcome::Effects(
        EffectsToolOutcome::new(
            ordered_effects(prefix)
                .into_iter()
                .map(|effect| {
                    EffectDisposition::NotExecuted(EffectNotExecuted {
                        effect_id: effect.effect_id().clone(),
                        reason: EffectNotExecutedReason::InterruptedBeforeStart,
                    })
                })
                .collect(),
        )
        .unwrap(),
    )
}

fn run_to_failpoint(
    prefix: &str,
    failpoint: JournalFailpoint,
    executor: &mut FakeEffectExecutor,
) -> (FakeJournal, FixtureProvider, DeterministicIds) {
    let mut journal = journal(prefix);
    journal.arm_failpoint(failpoint);
    let mut provider = tool_provider(prefix);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();
    assert!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "run remote mutation",
            )
            .is_err()
    );
    (journal, provider, runtime_ids)
}

#[test]
fn interrupt_request_is_durable_but_is_not_a_cancellation_fact() {
    let prefix = "request";
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
    let (mut journal, _provider, mut runtime_ids) = run_to_failpoint(
        prefix,
        JournalFailpoint::BeforeEffectStartPublish,
        &mut executor,
    );

    RuntimeDriver::default()
        .request_turn_interrupt(&mut journal, &mut runtime_ids)
        .unwrap();
    let turn = journal.projection().current_turn().unwrap();
    assert_eq!(turn.lifecycle(), TurnLifecycle::Interrupting);
    assert!(turn.terminal().is_none());
    assert_eq!(executor.call_count(), 0);
    assert!(!journal.records().iter().any(|transaction| {
        transaction.events().iter().any(|record| {
            matches!(
                record.event(),
                codepursuit_core::ReducerEvent::TurnInterrupted
                    | codepursuit_core::ReducerEvent::RecoveryRequired
            )
        })
    }));

    let reopened = FakeJournal::from_durable_records(
        initial(prefix),
        journal.records().to_vec(),
        DeterministicClock::new(
            40_000,
            1,
            typed_id(format!("{prefix}-restart-clock"), TimestampSource::new),
        )
        .unwrap(),
        DeterministicIds::new(format!("{prefix}-restart-journal")).unwrap(),
    )
    .unwrap();
    assert_eq!(reopened.projection(), journal.projection());
    assert_eq!(reopened.ledger(), journal.ledger());
}

#[test]
fn recovery_does_not_treat_a_new_cancel_handle_as_proof_about_old_dispatch() {
    let prefix = "interrupt-reopen-provider";
    let mut live = journal(prefix);
    let mut ids = DeterministicIds::new(prefix).unwrap();
    RuntimeDriver::default()
        .start_turn_step(
            &mut live,
            &mut ids,
            typed_id(format!("{prefix}-turn"), TurnId::new),
            "start Provider work",
        )
        .unwrap();
    RuntimeDriver::default()
        .request_turn_interrupt(&mut live, &mut ids)
        .unwrap();

    let mut reopened = FakeJournal::from_durable_records(
        initial(prefix),
        live.records().to_vec(),
        DeterministicClock::new(
            40_000,
            1,
            typed_id(format!("{prefix}-restart-clock"), TimestampSource::new),
        )
        .unwrap(),
        DeterministicIds::new(format!("{prefix}-restart-journal")).unwrap(),
    )
    .unwrap();
    let mut provider = FixtureProvider::new(Vec::new()).with_cancellation_outcome(
        codepursuit_core::ProviderCancellationOutcome::ProviderConfirmedCancelled,
    );
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut recovery_ids = DeterministicIds::new(format!("{prefix}-recovery")).unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut reopened,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut recovery_ids,
            )
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert!(provider.cancellation_transcript().is_empty());
    assert_eq!(
        reopened.projection().current_attempt().unwrap().outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
}

#[test]
fn interrupt_before_effect_start_blocks_dispatch_and_finishes_interrupted() {
    let prefix = "prepared";
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run")
        .with_cancellation_outcome(EffectOutcome::Cancelled);
    let (mut journal, mut provider, mut runtime_ids) = run_to_failpoint(
        prefix,
        JournalFailpoint::BeforeEffectStartPublish,
        &mut executor,
    );

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids,)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(executor.cancellation_count(), 0);
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert_eq!(call.effect().unwrap().phase(), ToolEffectPhase::Prepared);
    assert_eq!(
        call.committed_outcome(),
        Some(&CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
            reason: ToolNotExecutedReason::InterruptedBeforeStart,
        },))
    );
    let envelope = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .find_map(|record| match record.event() {
            codepursuit_core::ReducerEvent::ToolOutcomeCommitted { .. } => {
                record.durable_event_envelope()
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(envelope.schema_version, DURABLE_EVENT_SCHEMA_VERSION);
}

#[test]
fn confirmed_cancel_is_recorded_before_tool_outcome_and_turn_interrupted() {
    let prefix = "cancelled";
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not dispatch")
        .with_cancellation_outcome(EffectOutcome::Cancelled);
    let (mut journal, mut provider, mut runtime_ids) = run_to_failpoint(
        prefix,
        JournalFailpoint::AfterEffectStartPublish,
        &mut executor,
    );
    assert_eq!(executor.call_count(), 0);

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids,)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(executor.cancellation_count(), 1);
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert_eq!(
        call.effect().unwrap().phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Cancelled)
    );
    assert_eq!(
        call.committed_outcome(),
        Some(&CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: ids(prefix).2,
            outcome: EffectOutcome::Cancelled,
            result: None,
        }))
    );
    let tail: Vec<&codepursuit_core::ReducerEvent> = journal
        .records()
        .iter()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .flat_map(|transaction| transaction.events().iter().map(|record| record.event()))
        .collect();
    assert!(matches!(
        tail.as_slice(),
        [
            codepursuit_core::ReducerEvent::TurnInterruptRequested,
            codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                outcome: EffectOutcome::Cancelled,
                ..
            },
            codepursuit_core::ReducerEvent::ToolOutcomeCommitted { .. },
            codepursuit_core::ReducerEvent::TurnInterrupted,
        ]
    ));
}

#[test]
fn unconfirmed_cancel_records_unknown_and_requires_recovery_without_continuation() {
    let prefix = "unknown-cancel";
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not dispatch")
        .with_cancellation_outcome(EffectOutcome::OutcomeUnknown);
    let (mut journal, mut provider, mut runtime_ids) = run_to_failpoint(
        prefix,
        JournalFailpoint::AfterEffectStartPublish,
        &mut executor,
    );

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids,)
            .unwrap(),
        TurnTerminalState::RecoveryRequired
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(executor.cancellation_count(), 1);
    assert_eq!(provider.transcript().len(), 1);
    assert_eq!(
        journal.projection().current_attempt().unwrap().tool_calls()[0].committed_outcome(),
        Some(&CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: ids(prefix).2,
            outcome: EffectOutcome::OutcomeUnknown,
            result: None,
        }))
    );
}

#[test]
fn durable_applied_outcome_wins_a_later_interrupt_race() {
    let prefix = "applied-wins";
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "already durable")
        .with_cancellation_outcome(EffectOutcome::Cancelled);
    let (mut journal, mut provider, mut runtime_ids) = run_to_failpoint(
        prefix,
        JournalFailpoint::BeforeToolOutcomePublish,
        &mut executor,
    );
    assert_eq!(executor.call_count(), 1);

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids,)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert_eq!(executor.cancellation_count(), 0);
    assert_eq!(
        journal.projection().current_attempt().unwrap().tool_calls()[0].committed_outcome(),
        Some(&CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: ids(prefix).2,
            outcome: EffectOutcome::Applied,
            result: Some(
                ToolResult::text(
                    "already durable",
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            ),
        }))
    );
}

#[test]
fn multi_effect_interrupt_after_second_dispatch_preserves_each_outcome_and_stops_new_work() {
    for (case, cancellation, expected_terminal) in [
        (
            "applied",
            EffectOutcome::Applied,
            TurnTerminalState::Interrupted,
        ),
        (
            "cancelled",
            EffectOutcome::Cancelled,
            TurnTerminalState::Interrupted,
        ),
        (
            "unknown",
            EffectOutcome::OutcomeUnknown,
            TurnTerminalState::RecoveryRequired,
        ),
    ] {
        let prefix = format!("multi-interrupt-{case}");
        let mut live_journal = journal(&prefix);
        let mut provider = tool_provider(&prefix);
        let mut planner = ordered_planner(&prefix);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let mut executor = FakeEffectExecutor::scripted(vec![
            FakeEffectStep::returned(EffectOutcome::Applied, "first durable result"),
            FakeEffectStep::fail_after_dispatch("injected after second dispatch"),
        ]);
        let mut runtime_ids = DeterministicIds::new(&prefix).unwrap();

        let error = RuntimeDriver::default()
            .run_turn(
                &mut live_journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "run ordered remote mutation",
            )
            .unwrap_err();
        assert!(error.to_string().contains("injected after second dispatch"));
        assert_eq!(
            executor
                .invocations()
                .iter()
                .map(|request| request.effect().effect_id().as_str())
                .collect::<Vec<_>>(),
            vec![
                ordered_effects(&prefix)[0].effect_id().as_str(),
                ordered_effects(&prefix)[1].effect_id().as_str(),
            ]
        );
        let call = &live_journal
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()[0];
        assert_eq!(call.effects().len(), 2);
        assert_eq!(
            call.effects()[0].phase(),
            ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
        );
        assert_eq!(call.effects()[1].phase(), ToolEffectPhase::Started);
        assert!(call.committed_outcome().is_none());

        let records = live_journal.records().to_vec();
        let restart_boundary = records.len();
        let mut reopened = FakeJournal::from_durable_records(
            initial(&prefix),
            records,
            DeterministicClock::new(
                60_000,
                1,
                typed_id(format!("{prefix}-restart-clock"), TimestampSource::new),
            )
            .unwrap(),
            DeterministicIds::new(format!("{prefix}-restart-journal")).unwrap(),
        )
        .unwrap();
        let mut quiet_provider = FixtureProvider::new(Vec::new());
        let mut cancellation_executor =
            FakeEffectExecutor::single(EffectOutcome::Failed, "must not execute")
                .with_cancellation_outcome(cancellation);
        let mut restart_ids = DeterministicIds::new(format!("{prefix}-restart")).unwrap();

        assert_eq!(
            RuntimeDriver::default()
                .interrupt_turn(
                    &mut reopened,
                    &mut quiet_provider,
                    &mut cancellation_executor,
                    &mut restart_ids,
                )
                .unwrap(),
            expected_terminal
        );
        assert_eq!(cancellation_executor.call_count(), 0);
        assert_eq!(cancellation_executor.cancellation_count(), 1);
        assert_eq!(
            cancellation_executor.cancellations()[0]
                .effect()
                .effect_id(),
            ordered_effects(&prefix)[1].effect_id()
        );
        assert!(quiet_provider.transcript().is_empty());
        assert!(quiet_provider.cancellation_transcript().is_empty());
        assert_eq!(
            reopened.projection().current_turn().unwrap().terminal(),
            Some(expected_terminal)
        );
        let call = &reopened
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()[0];
        assert_eq!(
            call.effects().len(),
            2,
            "third effect must remain unstarted"
        );
        assert_eq!(
            call.committed_outcome(),
            Some(&ordered_outcome(
                &prefix,
                EffectOutcome::Applied,
                cancellation,
                [Some("first durable result"), None],
                EffectNotExecutedReason::InterruptedBeforeStart,
            ))
        );
        let aggregate_envelope = reopened
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .find(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolOutcomeCommitted {
                        outcome: CanonicalToolOutcome::Effects(_),
                        ..
                    }
                )
            })
            .unwrap()
            .durable_event_envelope()
            .unwrap();
        assert_eq!(
            aggregate_envelope.schema_version,
            DURABLE_EVENT_SCHEMA_VERSION
        );
        let settlement_events: Vec<&codepursuit_core::ReducerEvent> = reopened.records()
            [restart_boundary..]
            .iter()
            .flat_map(|transaction| transaction.events())
            .map(|record| record.event())
            .collect();
        assert!(matches!(
            settlement_events.as_slice(),
            [
                codepursuit_core::ReducerEvent::TurnInterruptRequested,
                codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded { outcome, .. },
                codepursuit_core::ReducerEvent::ToolOutcomeCommitted { .. },
                terminal,
            ] if *outcome == cancellation
                && matches!(
                    (expected_terminal, terminal),
                    (
                        TurnTerminalState::Interrupted,
                        codepursuit_core::ReducerEvent::TurnInterrupted,
                    ) | (
                        TurnTerminalState::RecoveryRequired,
                        codepursuit_core::ReducerEvent::RecoveryRequired,
                    )
                )
        ));
        let replayed = reopened.replay().unwrap();
        assert_eq!(&replayed.projection, reopened.projection());
        assert_eq!(replayed.ledger, reopened.ledger());
    }
}

#[test]
fn normal_multi_effect_failure_preserves_partial_success_and_skips_the_remainder() {
    let prefix = "multi-normal-failure";
    let mut journal = journal(prefix);
    let mut provider = tool_provider(prefix);
    let mut planner = ordered_planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, "first applied"),
        FakeEffectStep::returned(EffectOutcome::Failed, "second failed"),
    ]);
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();

    let error = RuntimeDriver::default()
        .run_turn(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut executor,
            &mut runtime_ids,
            typed_id(format!("{prefix}-turn"), TurnId::new),
            "run ordered remote mutation",
        )
        .unwrap_err();
    assert!(matches!(
        error,
        RuntimeDriverError::Port {
            boundary: "Provider send",
            ..
        }
    ));
    assert_eq!(executor.call_count(), 2);
    let first_attempt = &journal.projection().current_turn().unwrap().attempts()[0];
    let call = &first_attempt.tool_calls()[0];
    assert_eq!(call.effects().len(), 2);
    assert_eq!(
        call.committed_outcome(),
        Some(&ordered_outcome(
            prefix,
            EffectOutcome::Applied,
            EffectOutcome::Failed,
            [Some("first applied"), Some("second failed")],
            EffectNotExecutedReason::PriorEffectDidNotApply,
        ))
    );
}

#[test]
fn interrupt_after_a_durable_multi_effect_failure_preserves_the_original_stop_reason() {
    let prefix = "multi-failure-before-interrupt";
    let mut journal = journal(prefix);
    journal.arm_failpoint(JournalFailpoint::BeforeToolOutcomePublish);
    let mut provider = tool_provider(prefix);
    let mut planner = ordered_planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, "first applied"),
        FakeEffectStep::returned(EffectOutcome::Failed, "second failed"),
    ]);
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
                "run ordered remote mutation",
            )
            .is_err()
    );
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert_eq!(call.effects().len(), 2);
    assert_eq!(
        call.effects()[1].phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Failed)
    );
    assert!(call.committed_outcome().is_none());

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert_eq!(executor.call_count(), 2);
    assert_eq!(executor.cancellation_count(), 0);
    assert_eq!(
        journal.projection().current_attempt().unwrap().tool_calls()[0].committed_outcome(),
        Some(&ordered_outcome(
            prefix,
            EffectOutcome::Applied,
            EffectOutcome::Failed,
            [Some("first applied"), Some("second failed")],
            EffectNotExecutedReason::PriorEffectDidNotApply,
        ))
    );
}

#[test]
fn every_started_effect_recovery_class_fails_closed_without_redispatch() {
    for (case, recovery) in [
        ("safe", EffectRecovery::SafeRetry),
        (
            "idempotent",
            EffectRecovery::RetryWithIdempotencyKey(
                IdempotencyKey::new("fixture-idempotency-key").unwrap(),
            ),
        ),
        ("reconcile", EffectRecovery::ReconcileBeforeRetry),
        ("manual", EffectRecovery::ManualRecovery),
    ] {
        let prefix = format!("recovery-class-{case}");
        let mut live_journal = journal(&prefix);
        live_journal.arm_failpoint(JournalFailpoint::AfterEffectStartPublish);
        let mut provider = tool_provider(&prefix);
        let mut active_planner = planner_with_recovery(&prefix, recovery);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let mut executor = FakeEffectExecutor::scripted(Vec::new());
        let mut runtime_ids = DeterministicIds::new(&prefix).unwrap();

        assert!(
            RuntimeDriver::default()
                .run_turn(
                    &mut live_journal,
                    &mut provider,
                    &mut active_planner,
                    &mut authorizer,
                    &mut approval,
                    &mut executor,
                    &mut runtime_ids,
                    typed_id(format!("{prefix}-turn"), TurnId::new),
                    "run remote mutation",
                )
                .is_err()
        );
        assert_eq!(executor.call_count(), 0);
        assert_eq!(
            live_journal
                .projection()
                .current_attempt()
                .unwrap()
                .tool_calls()[0]
                .effect()
                .unwrap()
                .phase(),
            ToolEffectPhase::Started
        );

        let mut reopened = FakeJournal::from_durable_records(
            initial(&prefix),
            live_journal.records().to_vec(),
            DeterministicClock::new(
                70_000,
                1,
                typed_id(format!("{prefix}-restart-clock"), TimestampSource::new),
            )
            .unwrap(),
            DeterministicIds::new(format!("{prefix}-restart-journal")).unwrap(),
        )
        .unwrap();
        let mut quiet_provider = FixtureProvider::new(Vec::new());
        let mut unused_planner = planner(&prefix);
        let mut unused_authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut unused_approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let mut recovery_executor = FakeEffectExecutor::scripted(Vec::new());
        let mut recovery_ids = DeterministicIds::new(format!("{prefix}-recovery")).unwrap();

        assert_eq!(
            RuntimeDriver::default()
                .recover_turn(
                    &mut reopened,
                    &mut quiet_provider,
                    &mut unused_planner,
                    &mut unused_authorizer,
                    &mut unused_approval,
                    &mut recovery_executor,
                    &mut recovery_ids,
                )
                .unwrap(),
            TurnTerminalState::RecoveryRequired
        );
        assert_eq!(recovery_executor.call_count(), 0);
        let records_after_first_recovery = reopened.records().len();
        assert_eq!(
            reopened
                .projection()
                .current_attempt()
                .unwrap()
                .tool_calls()[0]
                .committed_outcome(),
            Some(&CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: ids(&prefix).2,
                outcome: EffectOutcome::OutcomeUnknown,
                result: None,
            }))
        );

        let mut second_ids = DeterministicIds::new(format!("{prefix}-second-recovery")).unwrap();
        assert_eq!(
            RuntimeDriver::default()
                .recover_turn(
                    &mut reopened,
                    &mut quiet_provider,
                    &mut unused_planner,
                    &mut unused_authorizer,
                    &mut unused_approval,
                    &mut recovery_executor,
                    &mut second_ids,
                )
                .unwrap(),
            TurnTerminalState::RecoveryRequired
        );
        assert_eq!(recovery_executor.call_count(), 0);
        assert_eq!(reopened.records().len(), records_after_first_recovery);
    }
}

#[test]
fn interrupt_before_authorization_or_approval_records_not_executed_without_dispatch() {
    for (case, failpoint, ordered) in [
        (
            "before-authorization",
            JournalFailpoint::BeforeToolAuthorizationPublish,
            false,
        ),
        (
            "before-approval-resolution",
            JournalFailpoint::BeforeToolApprovalResolutionPublish,
            true,
        ),
    ] {
        let prefix = format!("interrupt-{case}");
        let mut journal = journal(&prefix);
        journal.arm_failpoint(failpoint);
        let mut provider = tool_provider(&prefix);
        let mut active_planner = if ordered {
            ordered_planner(&prefix)
        } else {
            planner(&prefix)
        };
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let mut executor = FakeEffectExecutor::scripted(Vec::new());
        let mut runtime_ids = DeterministicIds::new(&prefix).unwrap();

        assert!(
            RuntimeDriver::default()
                .run_turn(
                    &mut journal,
                    &mut provider,
                    &mut active_planner,
                    &mut authorizer,
                    &mut approval,
                    &mut executor,
                    &mut runtime_ids,
                    typed_id(format!("{prefix}-turn"), TurnId::new),
                    "run remote mutation",
                )
                .is_err()
        );
        let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
        assert!(call.intent().is_some());
        assert!(call.effects().is_empty());
        assert!(call.committed_outcome().is_none());

        assert_eq!(
            RuntimeDriver::default()
                .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids)
                .unwrap(),
            TurnTerminalState::Interrupted
        );
        assert_eq!(executor.call_count(), 0);
        assert_eq!(executor.cancellation_count(), 0);
        let expected = if ordered {
            ordered_interrupted_before_start(&prefix)
        } else {
            CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::InterruptedBeforeStart,
            })
        };
        assert_eq!(
            journal.projection().current_attempt().unwrap().tool_calls()[0].committed_outcome(),
            Some(&expected)
        );
        let replayed = journal.replay().unwrap();
        assert_eq!(&replayed.projection, journal.projection());
        assert_eq!(replayed.ledger, journal.ledger());
    }
}

#[test]
fn interrupt_before_intent_exists_records_not_executed() {
    let prefix = "interrupt-before-intent";
    let mut journal = journal(prefix);
    journal.arm_failpoint(JournalFailpoint::BeforeToolIntentPublish);
    let mut provider = tool_provider(prefix);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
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
                "run remote mutation",
            )
            .is_err()
    );
    let call = &journal.projection().current_attempt().unwrap().tool_calls()[0];
    assert!(call.intent().is_none());
    assert!(call.committed_outcome().is_none());

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(executor.cancellation_count(), 0);
    assert!(matches!(
        journal.projection().current_attempt().unwrap().tool_calls()[0].committed_outcome(),
        Some(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
            reason: ToolNotExecutedReason::ProposalRejected { .. },
        }))
    ));
    let replayed = journal.replay().unwrap();
    assert_eq!(&replayed.projection, journal.projection());
    assert_eq!(replayed.ledger, journal.ledger());
}

#[test]
fn provider_cancel_confirmation_closes_the_attempt_before_turn_interrupted() {
    let prefix = "provider-cancel";
    let attempt_id = ids(prefix).0;
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: codepursuit_core::ProviderTerminal::provider_confirmed_cancelled(),
            },
        ],
    }])
    .with_cancellation_outcome(
        codepursuit_core::ProviderCancellationOutcome::ProviderConfirmedCancelled,
    );
    let mut journal = journal(prefix);
    journal.arm_failpoint(JournalFailpoint::BeforeProviderTransportPublish);
    let mut planner = planner(prefix);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "unused");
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
                "cancel provider",
            )
            .is_err()
    );

    assert_eq!(
        RuntimeDriver::default()
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut runtime_ids,)
            .unwrap(),
        TurnTerminalState::Interrupted
    );
    assert_eq!(provider.cancellation_transcript(), &[attempt_id]);
    let attempt = journal.projection().current_attempt().unwrap();
    assert!(attempt.transport_ended());
    assert_eq!(
        attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Cancelled)
    );
}

#[test]
fn interrupt_after_commit_barrier_is_rejected_without_reopening_the_turn() {
    fn apply(state: SessionState, action: codepursuit_core::ReducerAction) -> SessionState {
        codepursuit_core::reduce(
            &state,
            codepursuit_core::ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap()
        .into_state()
    }

    let attempt_id = typed_id("barrier-attempt".to_owned(), ModelAttemptId::new);
    let state = apply(
        SessionState::new(typed_id("barrier-session".to_owned(), SessionId::new)),
        codepursuit_core::ReducerAction::StartTurn {
            turn_id: typed_id("barrier-turn".to_owned(), TurnId::new),
        },
    );
    let state = apply(
        state,
        codepursuit_core::ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
    );
    let state = apply(
        state,
        codepursuit_core::ReducerAction::CommitAssistantItem {
            attempt_id: attempt_id.clone(),
            item: codepursuit_core::CommittedAssistantItem::new(
                typed_id(
                    "barrier-assistant".to_owned(),
                    codepursuit_protocol::AssistantItemId::new,
                ),
                "fixture response",
            )
            .unwrap(),
        },
    );
    let state = apply(
        state,
        codepursuit_core::ReducerAction::RecordProviderTransportEnded {
            attempt_id: attempt_id.clone(),
        },
    );
    let state = apply(
        state,
        codepursuit_core::ReducerAction::RecordModelAttemptTerminal {
            attempt_id,
            outcome: codepursuit_core::ModelAttemptOutcome::Completed,
        },
    );
    let state = apply(state, codepursuit_core::ReducerAction::BeginTurnCommit);
    assert!(matches!(
        codepursuit_core::reduce(
            &state,
            codepursuit_core::ReducerCommand {
                expected_revision: state.revision(),
                action: codepursuit_core::ReducerAction::RequestTurnInterrupt,
            },
        ),
        Err(codepursuit_core::ReducerError::CommitBarrierCrossed)
    ));
    assert_eq!(
        state.current_turn().unwrap().lifecycle(),
        TurnLifecycle::Committing
    );
}
