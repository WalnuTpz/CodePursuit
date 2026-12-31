use codepursuit_core::{
    ApprovalPort, ApprovalResolution, AuthorizationDecision, EffectExecutor, EffectRecovery,
    ProviderPort, ProviderTerminal, RuntimeDriver, RuntimeDriverError, RuntimePortError,
    RuntimeProgress, RuntimeStep, SessionState, ToolEffectPhase, ToolIntent, TurnTerminalState,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CanonicalToolOutcome, EffectId, EffectOutcome,
    ModelAttemptId, NotExecutedToolOutcome, SessionId, TimestampSource, ToolCallId,
    ToolNotExecutedReason, ToolOutcomeCommittedPayload, ToolResultContent, TurnId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeEffectExecutor, FakeJournal, FakeToolPlanner,
    FixtureProvider, FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest,
    RecordingAuthorizer, ScriptedApproval,
};

macro_rules! id {
    ($kind:ident, $value:literal) => {
        $kind::new($value).unwrap()
    };
}

fn journal(name: &str) -> FakeJournal {
    FakeJournal::new(
        SessionState::new(SessionId::new(format!("{name}-session")).unwrap()),
        DeterministicClock::new(
            1_000,
            1,
            TimestampSource::new(format!("{name}-clock")).unwrap(),
        )
        .unwrap(),
        DeterministicIds::new(format!("{name}-journal")).unwrap(),
    )
}

fn tool_events(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
) -> Vec<FixtureProviderEvent> {
    vec![
        FixtureProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            name: "read_file".to_owned(),
        },
        FixtureProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: "{\"path\":".to_owned(),
        },
        FixtureProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: "\"README.md\"}".to_owned(),
        },
        FixtureProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            arguments: "{\"path\":\"README.md\"}".to_owned(),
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

fn assistant_exchange(
    attempt_id: &ModelAttemptId,
    assistant_item_id: &AssistantItemId,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Continue {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id.clone()],
                tool_call_ids: Vec::new(),
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

struct PendingApproval;

impl ApprovalPort for PendingApproval {
    fn decide(
        &mut self,
        _approval_id: &ApprovalId,
        _intent: &ToolIntent,
    ) -> Result<Option<ApprovalResolution>, RuntimePortError> {
        Ok(None)
    }
}

#[test]
fn runtime_step_handoffs_expose_durable_state_before_each_dispatch() {
    let attempt_1 = id!(ModelAttemptId, "step-attempt-1");
    let attempt_2 = id!(ModelAttemptId, "step-attempt-2");
    let tool_call_id = id!(ToolCallId, "step-call");
    let effect_id = id!(EffectId, "step-effect");
    let assistant_item_id = id!(AssistantItemId, "step-assistant");
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: tool_events(&attempt_1, &tool_call_id),
        },
        assistant_exchange(&attempt_2, &assistant_item_id),
    ]);
    let mut journal = journal("step");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        effect_id.clone(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "README contents");
    let mut runtime_ids = DeterministicIds::new("step").unwrap();
    let mut driver = RuntimeDriver::default();

    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut runtime_ids,
            id!(TurnId, "step-turn"),
            "read README",
        )
        .unwrap()
    else {
        panic!("starting a turn must hand off the first Provider dispatch");
    };
    assert_eq!(attempt_id, attempt_1);
    assert!(provider.transcript().is_empty());
    let durable_attempt = journal.projection().current_attempt().unwrap();
    assert_eq!(durable_attempt.id(), &attempt_1);
    assert!(!durable_attempt.transport_ended());
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());

    let provider_completion = ProviderPort::send(&mut provider, request);
    let RuntimeStep::EffectDispatch(dispatch) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            attempt_id,
            provider_completion,
        )
        .unwrap()
    else {
        panic!("the accepted Tool call must hand off its effect dispatch");
    };
    let dispatched = dispatch.request();
    let attempt_id = dispatched.attempt_id().clone();
    let dispatched_tool_call_id = dispatched.intent().tool_call_id().clone();
    let intent_digest = dispatched.intent().digest().clone();
    let dispatched_effect_id = dispatched.effect().effect_id().clone();
    assert_eq!(attempt_id, attempt_1);
    assert_eq!(dispatched_tool_call_id, tool_call_id);
    assert_eq!(dispatched_effect_id, effect_id);
    assert_eq!(executor.call_count(), 0);
    let durable_call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert!(durable_call.committed_outcome().is_none());
    assert_eq!(durable_call.effects()[0].phase(), ToolEffectPhase::Started);
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());

    let effect_completion = EffectExecutor::execute(&mut executor, *dispatch);
    let RuntimeStep::ProviderDispatch {
        attempt_id: continuation_attempt_id,
        request,
    } = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            attempt_id,
            dispatched_tool_call_id,
            intent_digest,
            dispatched_effect_id,
            effect_completion,
            Ok(None),
        )
        .unwrap()
    else {
        panic!("the committed Tool outcome must hand off the continuation dispatch");
    };
    assert_eq!(continuation_attempt_id, attempt_2);
    assert_eq!(provider.transcript().len(), 1);
    let durable_call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert!(durable_call.committed_outcome().is_some());
    assert_eq!(
        durable_call.effects()[0].phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
    );
    assert_eq!(
        journal.projection().current_attempt().unwrap().id(),
        &attempt_2
    );
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());

    let provider_completion = ProviderPort::send(&mut provider, request);
    let terminal = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            continuation_attempt_id,
            provider_completion,
        )
        .unwrap();
    assert_eq!(
        terminal,
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    );
    assert_eq!(provider.transcript().len(), 2);
    assert_eq!(
        journal.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());
}

#[test]
fn natural_timeout_becomes_recovery_required_while_retaining_handler_result() {
    let attempt_id = id!(ModelAttemptId, "timeout-settlement-attempt-1");
    let tool_call_id = id!(ToolCallId, "timeout-call");
    let effect_id = id!(EffectId, "timeout-effect");
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: tool_events(&attempt_id, &tool_call_id),
    }]);
    let mut journal = journal("timeout-settlement");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        effect_id,
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::TimedOut, "timeout output");
    let mut runtime_ids = DeterministicIds::new("timeout-settlement").unwrap();
    let mut driver = RuntimeDriver::default();

    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut runtime_ids,
            id!(TurnId, "timeout-turn"),
            "run a command with a natural timeout",
        )
        .unwrap()
    else {
        panic!("starting a turn must hand off a Provider dispatch");
    };
    let RuntimeStep::EffectDispatch(dispatch) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            attempt_id,
            ProviderPort::send(&mut provider, request),
        )
        .unwrap()
    else {
        panic!("the accepted Tool call must hand off its effect dispatch");
    };
    let dispatched = dispatch.request();
    let dispatched_attempt_id = dispatched.attempt_id().clone();
    let dispatched_tool_call_id = dispatched.intent().tool_call_id().clone();
    let dispatched_intent_digest = dispatched.intent().digest().clone();
    let dispatched_effect_id = dispatched.effect().effect_id().clone();
    let effect_completion = EffectExecutor::execute(&mut executor, *dispatch);
    let settled = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            dispatched_attempt_id,
            dispatched_tool_call_id,
            dispatched_intent_digest,
            dispatched_effect_id,
            effect_completion,
            Ok(None),
        )
        .expect("a natural timeout must be classified before reducer settlement");

    assert_eq!(
        settled,
        RuntimeStep::Blocked(RuntimeProgress::Terminal(
            TurnTerminalState::RecoveryRequired
        ))
    );
    let durable_call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(
        durable_call.effects()[0].phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::OutcomeUnknown)
    );
    assert_eq!(
        durable_call.effects()[0]
            .result()
            .expect("timeout result is retained")
            .content(),
        &ToolResultContent::Text("timeout output".to_owned())
    );
    assert!(durable_call.committed_outcome().is_some());
    assert_eq!(journal.replay().unwrap().projection, *journal.projection());
}

#[test]
fn provider_completion_identity_mismatch_does_not_advance_the_journal() {
    let mut journal = journal("step-mismatch");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        id!(EffectId, "step-mismatch-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut runtime_ids = DeterministicIds::new("step-mismatch").unwrap();
    let mut driver = RuntimeDriver::default();

    let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
        .start_turn_step(
            &mut journal,
            &mut runtime_ids,
            id!(TurnId, "step-mismatch-turn"),
            "read README",
        )
        .unwrap()
    else {
        panic!("starting a turn must hand off a Provider dispatch");
    };
    assert_eq!(attempt_id, id!(ModelAttemptId, "step-mismatch-attempt-1"));
    let projection_before = journal.projection().clone();
    let ledger_before = journal.ledger().to_vec();

    assert_eq!(
        driver.complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut runtime_ids,
            id!(ModelAttemptId, "different-attempt"),
            Ok(Vec::new()),
        ),
        Err(RuntimeDriverError::DispatchIdentityMismatch)
    );
    assert_eq!(
        journal.projection().revision(),
        projection_before.revision()
    );
    assert_eq!(journal.projection(), &projection_before);
    assert_eq!(journal.ledger(), ledger_before);
    assert_eq!(planner.call_count(), 0);
    assert!(authorizer.observed().is_empty());
    assert!(approval.observed().is_empty());
}

#[test]
fn runtime_consumes_the_accepted_stream_and_continues_only_with_committed_outcome() {
    let attempt_1 = id!(ModelAttemptId, "runtime-attempt-1");
    let attempt_2 = id!(ModelAttemptId, "runtime-attempt-2");
    let tool_call_id = id!(ToolCallId, "call-1");
    let effect_id = id!(EffectId, "effect-1");
    let assistant_item_id = id!(AssistantItemId, "assistant-1");
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: tool_events(&attempt_1, &tool_call_id),
        },
        assistant_exchange(&attempt_2, &assistant_item_id),
    ]);
    let mut journal = journal("roundtrip");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        effect_id,
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut pending = PendingApproval;
    let mut executor = FakeEffectExecutor::single(
        EffectOutcome::Applied,
        "handler detail remains process-local",
    );
    let mut runtime_ids = DeterministicIds::new("runtime").unwrap();

    let mut driver = RuntimeDriver::default();
    let progress = driver
        .run_turn_until_blocked(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut pending,
            &mut executor,
            &mut runtime_ids,
            id!(TurnId, "turn-1"),
            "read README",
        )
        .unwrap();
    assert!(matches!(progress, RuntimeProgress::ApprovalPending { .. }));
    let pending_call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(pending_call.approval().unwrap().decision(), None);
    assert!(pending_call.effects().is_empty());
    assert_eq!(executor.call_count(), 0);

    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    assert_eq!(
        driver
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
    assert_eq!(planner.call_count(), 1);
    assert_eq!(authorizer.observed().len(), 1);
    assert_eq!(approval.observed().len(), 1);
    assert_eq!(executor.call_count(), 1);
    let approved_intent = &approval.observed()[0].1;
    let executed_intent = executor.invocations()[0].intent();
    assert_eq!(approved_intent, executed_intent);
    assert_eq!(approved_intent.digest(), executed_intent.digest());
    assert_eq!(approved_intent.normalized_operation(), "read_file");
    assert_eq!(
        approved_intent.resources(),
        &["workspace:README.md".to_owned()]
    );
    assert_eq!(
        provider.transcript(),
        &[
            FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            FixtureProviderRequest::Continue {
                attempt_id: attempt_2,
            },
        ]
    );
    let first_call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(first_call.proposal().name(), "read_file");
    assert_eq!(
        first_call.proposal().finalized_arguments(),
        "{\"path\":\"README.md\"}"
    );
    assert!(first_call.committed_outcome().is_some());
    let replayed = journal.replay().unwrap();
    assert_eq!(replayed.projection, *journal.projection());
    assert_eq!(replayed.ledger, journal.ledger());
}

#[test]
fn finalized_call_without_surface_acceptance_remains_inert() {
    let attempt_id = id!(ModelAttemptId, "inert-attempt-1");
    let tool_call_id = id!(ToolCallId, "inert-call");
    let mut events = tool_events(&attempt_id, &tool_call_id);
    events.remove(4);
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }]);
    let mut journal = journal("inert");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        id!(EffectId, "inert-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "unused");
    let mut runtime_ids = DeterministicIds::new("inert").unwrap();

    assert!(matches!(
        RuntimeDriver::default().run_turn(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut executor,
            &mut runtime_ids,
            id!(TurnId, "inert-turn"),
            "do not execute an unaccepted call",
        ),
        Ok(TurnTerminalState::Failed)
    ));
    assert!(
        matches!(journal.projection().current_attempt().unwrap().terminal_detail().unwrap().cause(),
            Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
            if reason.as_str() == "Completed Provider batch lacks a safe accepted proposal"
        )
    );
    assert_eq!(planner.call_count(), 0);
    assert_eq!(executor.call_count(), 0);
    assert!(
        journal
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()
            .is_empty()
    );
}

#[test]
fn accepted_proposal_with_incomplete_terminal_never_reaches_planning_or_effects() {
    let attempt_id = id!(ModelAttemptId, "incomplete-attempt-1");
    let tool_call_id = id!(ToolCallId, "incomplete-call");
    let mut events = tool_events(&attempt_id, &tool_call_id);
    let FixtureProviderEvent::Terminal { terminal, .. } = events.last_mut().unwrap() else {
        panic!("fixture must end with a terminal event");
    };
    *terminal = ProviderTerminal::incomplete("fixture incomplete").unwrap();
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }]);
    let mut journal = journal("incomplete");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        id!(EffectId, "incomplete-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
    let mut runtime_ids = DeterministicIds::new("incomplete").unwrap();

    assert!(matches!(
        RuntimeDriver::default().run_turn(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut executor,
            &mut runtime_ids,
            id!(TurnId, "incomplete-turn"),
            "do not execute an incomplete proposal",
        ),
        Ok(TurnTerminalState::Failed)
    ));
    assert!(
        matches!(journal.projection().current_attempt().unwrap().terminal_detail().unwrap().cause(),
            Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
            if reason.as_str() == "non-success terminal outcome cannot carry an accepted proposal"
        )
    );
    assert_eq!(planner.call_count(), 0);
    assert_eq!(executor.call_count(), 0);
    assert_eq!(
        journal
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()
            .len(),
        0
    );
}

#[test]
fn proposal_acceptance_after_terminal_is_rejected_as_a_late_event() {
    let attempt_id = id!(ModelAttemptId, "late-attempt-1");
    let tool_call_id = id!(ToolCallId, "late-call");
    let mut events = tool_events(&attempt_id, &tool_call_id);
    let acceptance = events.remove(4);
    events.push(acceptance);
    let mut provider = FixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }]);
    let mut journal = journal("late");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        id!(EffectId, "late-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
    let mut runtime_ids = DeterministicIds::new("late").unwrap();

    assert!(matches!(
        RuntimeDriver::default().run_turn(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut executor,
            &mut runtime_ids,
            id!(TurnId, "late-turn"),
            "reject late acceptance",
        ),
        Ok(TurnTerminalState::Failed)
    ));
    assert!(
        matches!(journal.projection().current_attempt().unwrap().terminal_detail().unwrap().cause(),
            Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
            if reason.as_str() == "Provider lifecycle fact arrived after an end boundary"
        )
    );
    assert_eq!(planner.call_count(), 0);
    assert_eq!(executor.call_count(), 0);
    assert!(
        journal
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()
            .is_empty()
    );
}

#[test]
fn denied_approval_continues_with_not_executed_and_creates_no_effect() {
    let attempt_1 = id!(ModelAttemptId, "denied-attempt-1");
    let attempt_2 = id!(ModelAttemptId, "denied-attempt-2");
    let tool_call_id = id!(ToolCallId, "denied-call");
    let denied_payload = ToolOutcomeCommittedPayload {
        attempt_id: attempt_1.clone(),
        tool_call_id: tool_call_id.clone(),
        outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
            reason: ToolNotExecutedReason::ApprovalDenied,
        }),
    };
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: tool_events(&attempt_1, &tool_call_id),
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: attempt_2.clone(),
            },
            events: vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: id!(AssistantItemId, "denied-assistant"),
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: id!(AssistantItemId, "denied-assistant"),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_ids: vec![id!(AssistantItemId, "denied-assistant")],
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
    let mut journal = journal("denied");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        id!(EffectId, "denied-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "must not run");
    let mut runtime_ids = DeterministicIds::new("denied").unwrap();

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
                id!(TurnId, "denied-turn"),
                "read README",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(executor.call_count(), 0);
    let first_call = &journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert!(first_call.effect().is_none());
    assert_eq!(
        first_call.committed_outcome(),
        Some(&denied_payload.outcome)
    );
}

#[test]
fn standing_grant_for_the_exact_intent_digest_executes() {
    let attempt_id = id!(ModelAttemptId, "grant-attempt-1");
    let continuation_id = id!(ModelAttemptId, "grant-attempt-2");
    let tool_call_id = id!(ToolCallId, "grant-call");
    let assistant_item_id = id!(AssistantItemId, "grant-assistant");
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            events: tool_events(&attempt_id, &tool_call_id),
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: continuation_id.clone(),
            },
            events: vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: continuation_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: continuation_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: continuation_id.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: Vec::new(),
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: continuation_id.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: continuation_id,
                    terminal: ProviderTerminal::completed(),
                },
            ],
        },
    ]);
    let mut journal = journal("grant");
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        id!(EffectId, "grant-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::StandingGrant);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "grant result");
    let mut runtime_ids = DeterministicIds::new("grant").unwrap();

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
                id!(TurnId, "grant-turn"),
                "read README",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(executor.call_count(), 1);
    assert!(
        journal.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
            .committed_outcome()
            .is_some()
    );
}
