use codepursuit_core::{
    AuthorizationDecision, CasBlobReferenceV1, CasSensitivity, CommittedAssistantItem,
    ContextSummary, EffectRecovery, ExpectedWorkspaceBaseV1, IntentDigest, InvalidToolIntent,
    MANAGED_MUTATION_OPERATION_NAME_V1, MAX_CONTEXT_FRAGMENT_BYTES, ManagedMutationConflictReason,
    ManagedMutationOperation, ManagedMutationRecordV1, ManagedMutationRecoveryReason,
    ManagedMutationSettlement, ManagedMutationStatus, ModelAttemptOutcome, PlannedEffect,
    PlatformFileIdentityV1, ReducerAction, ReducerCommand, ReducerError, ReducerEvent,
    SessionState, Sha256Digest, ToolIntent, ToolIntentBindingV1, ToolPrincipal, ToolPrincipalKind,
    ToolProposal, TurnLifecycle, TurnTerminalState, WorkspaceRelativePathV1, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, DurableEvent, EffectId, EffectOutcome,
    LocalShellOutcomeCommittedPayload, LocalShellScope, LocalShellStartedPayload, ModelAttemptId,
    ReviewOutcomeCommittedPayload, ReviewStartedPayload, Revision, SessionId, ToolCallId, TurnId,
    WorkspaceId, WorkspaceMutationId,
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

fn apply(state: &SessionState, action: ReducerAction) -> SessionState {
    reduce(state, command(state, action)).unwrap().into_state()
}

fn proposal(value: &str) -> ToolProposal {
    ToolProposal::new(
        ToolCallId::new(value).unwrap(),
        "fixture_tool",
        "{\"fixture\":true}",
    )
    .unwrap()
}

fn assistant(value: &str) -> CommittedAssistantItem {
    CommittedAssistantItem::new(AssistantItemId::new(value).unwrap(), "fixture response").unwrap()
}

fn start_turn_and_attempt() -> SessionState {
    let state = SessionState::new(id!(SessionId, "session-1"));
    let state = apply(
        &state,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "turn-1"),
        },
    );
    apply(
        &state,
        ReducerAction::StartModelAttempt {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    )
}

#[test]
fn continuation_offer_and_source_selection_share_their_transactions() {
    use codepursuit_core::{
        ProviderContinuationCheckpoint, ProviderContinuationInput, ProviderContinuationOffer,
        ProviderTerminal, ProviderUsage, UsageFinality, UsageSource,
    };

    let state = start_turn_and_attempt();
    let first = id!(ModelAttemptId, "attempt-1");
    let offer = ProviderContinuationOffer {
        original_input: Some(ProviderContinuationInput::new("original".to_owned()).unwrap()),
        checkpoint: ProviderContinuationCheckpoint::new("checkpoint".to_owned()).unwrap(),
    };
    let usage = ProviderUsage::new(
        UsageSource::ProviderReported,
        UsageFinality::Final,
        Some(3),
        Some(65_536),
        None,
        None,
        Some(65_539),
    )
    .unwrap();
    let batch = |terminal, continuation_offer| ReducerAction::RecordProviderBatch {
        attempt_id: first.clone(),
        continuation_offer,
        observation: None,
        assistant_items: Vec::new(),
        proposals: Vec::new(),
        usage: vec![usage.clone()],
        diagnostics: Vec::new(),
        terminal,
    };
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                batch(ProviderTerminal::abnormal_eof(), Some(offer.clone())),
            ),
        )
        .unwrap_err(),
        ReducerError::InvalidProviderContinuationOffer
    );
    let reduction = reduce(
        &state,
        command(
            &state,
            batch(
                ProviderTerminal::incomplete("CONTINUATION").unwrap(),
                Some(offer),
            ),
        ),
    )
    .unwrap();
    assert!(matches!(
        reduction.events(),
        [
            ReducerEvent::ProviderUsageRecorded { .. },
            ReducerEvent::ProviderTerminalDetailRecorded { .. },
            ReducerEvent::ProviderTransportEnded { .. },
            ReducerEvent::ModelAttemptTerminalRecorded { .. },
            ReducerEvent::ProviderContinuationOffered { .. },
        ]
    ));
    assert!(reduction.events().last().unwrap().durable_event().is_none());
    let state = reduction.into_state();
    let next = id!(ModelAttemptId, "attempt-2");
    let reduction = reduce(
        &state,
        command(
            &state,
            ReducerAction::StartNativeContinuation {
                attempt_id: next.clone(),
                checkpoint_attempt_id: first.clone(),
            },
        ),
    )
    .unwrap();
    assert!(matches!(reduction.events(), [
        ReducerEvent::ModelAttemptStarted { attempt_id },
        ReducerEvent::ProviderContinuationSelected { attempt_id: selected, checkpoint_attempt_id },
    ] if attempt_id == &next && selected == &next && checkpoint_attempt_id == &first));
    assert!(reduction.events()[1].durable_event().is_none());
    let state = reduction.into_state();
    assert_eq!(
        state
            .current_attempt()
            .unwrap()
            .selected_checkpoint_attempt_id(),
        Some(&first)
    );
    let state = apply(
        &state,
        ReducerAction::RecordProviderBatch {
            attempt_id: next,
            continuation_offer: None,
            observation: None,
            assistant_items: Vec::new(),
            proposals: Vec::new(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::abnormal_eof(),
        },
    );
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::StartNativeContinuation {
                    attempt_id: id!(ModelAttemptId, "attempt-3"),
                    checkpoint_attempt_id: first,
                },
            ),
        )
        .unwrap_err(),
        ReducerError::UnresolvedOutcomeUnknown
    );
}

#[test]
fn unaccepted_provider_observation_is_atomic_and_preserves_acceptance_guards() {
    use codepursuit_core::{
        ObservedAssistantItem, ProviderDiagnostic, ProviderDiagnosticDisposition,
        ProviderOutputObservation, ProviderTerminal, ProviderUsage, UsageFinality, UsageSource,
    };

    let state = start_turn_and_attempt();
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let observation = ProviderOutputObservation::new(
        vec![ObservedAssistantItem::new(id!(AssistantItemId, "partial"), "café", 5).unwrap()],
        0,
        0,
    )
    .unwrap();
    let usage = ProviderUsage::new(
        UsageSource::ProviderReported,
        UsageFinality::Final,
        Some(4),
        Some(2),
        None,
        None,
        Some(6),
    )
    .unwrap();
    let diagnostic = ProviderDiagnostic::new(
        "response.optional",
        ProviderDiagnosticDisposition::Informational,
    )
    .unwrap();
    let action = |terminal, accepted: Vec<CommittedAssistantItem>, diagnostics| {
        ReducerAction::RecordProviderBatch {
            continuation_offer: None,
            attempt_id: attempt_id.clone(),
            observation: Some(observation.clone()),
            assistant_items: accepted,
            proposals: Vec::new(),
            usage: vec![usage.clone()],
            diagnostics,
            terminal,
        }
    };
    let reduction = reduce(
        &state,
        command(
            &state,
            action(
                ProviderTerminal::abnormal_eof(),
                Vec::new(),
                vec![diagnostic.clone()],
            ),
        ),
    )
    .unwrap();
    assert_eq!(
        reduction.state().revision(),
        Revision(state.revision().0 + 1)
    );
    assert!(matches!(reduction.events(), [
        ReducerEvent::ProviderUsageRecorded { .. },
        ReducerEvent::ProviderDiagnosticRecorded { .. },
        ReducerEvent::ProviderTerminalDetailRecorded { .. },
        ReducerEvent::ProviderOutputObserved { observation: actual, .. },
        ReducerEvent::ProviderTransportEnded { .. },
        ReducerEvent::ModelAttemptTerminalRecorded { outcome: ModelAttemptOutcome::OutcomeUnknown, .. },
    ] if actual == &observation));
    assert!(reduction.events()[3].durable_event().is_none());
    let attempt = reduction.state().current_attempt().unwrap();
    assert_eq!(
        attempt.provider_output_observation(),
        Some(&observation.metadata())
    );
    assert_eq!(attempt.usage(), std::slice::from_ref(&usage));
    assert_eq!(attempt.diagnostics(), std::slice::from_ref(&diagnostic));
    assert!(attempt.assistant_items().is_empty());
    assert!(attempt.tool_calls().is_empty());
    assert_eq!(
        attempt.terminal_detail(),
        Some(&ProviderTerminal::abnormal_eof())
    );

    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                action(
                    ProviderTerminal::completed(),
                    vec![assistant("accepted")],
                    Vec::new(),
                )
            )
        ),
        Err(ReducerError::InvalidProviderOutputObservation)
    );
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                action(
                    ProviderTerminal::abnormal_eof(),
                    vec![assistant("accepted")],
                    Vec::new(),
                )
            )
        ),
        Err(ReducerError::ProviderBatchAcceptanceForbidden)
    );
    let unsafe_diagnostic = ProviderDiagnostic::new(
        "response.unsafe",
        ProviderDiagnosticDisposition::RejectedUnsafe,
    )
    .unwrap();
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                action(
                    ProviderTerminal::abnormal_eof(),
                    Vec::new(),
                    vec![unsafe_diagnostic],
                )
            )
        ),
        Err(ReducerError::InvalidProviderOutputObservation)
    );
    assert!(
        state
            .current_attempt()
            .unwrap()
            .provider_output_observation()
            .is_none()
    );
}

fn pending_approval_state() -> (SessionState, ModelAttemptId, ToolIntent, ApprovalId) {
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let intent = intent_for("call-approval-note", "effect-approval-note");
    let mut state = start_turn_and_attempt();
    state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(
                intent.tool_call_id().clone(),
                "fixture_tool",
                "{\"fixture\":true}",
            )
            .unwrap(),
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
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
    );
    let approval_id = id!(ApprovalId, "approval-note");
    state = apply(
        &state,
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
    );
    (state, attempt_id, intent, approval_id)
}

fn planned_effect(value: &str) -> PlannedEffect {
    PlannedEffect::new(
        EffectId::new(value).unwrap(),
        EffectRecovery::ManualRecovery,
    )
}

fn principal() -> ToolPrincipal {
    ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        "fixture",
        id!(WorkspaceId, "workspace-1"),
    )
    .unwrap()
}

#[test]
fn approval_rejection_note_is_deny_only_nonblank_and_byte_limited() {
    let (state, attempt_id, intent, approval_id) = pending_approval_state();
    let action = |decision, rejection_note| ReducerAction::ResolveToolApproval {
        attempt_id: attempt_id.clone(),
        tool_call_id: intent.tool_call_id().clone(),
        intent_digest: intent.digest().clone(),
        approval_id: approval_id.clone(),
        decision,
        rejection_note,
    };

    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                action(ApprovalDecision::AllowOnce, Some("not a denial".to_owned()))
            ),
        )
        .unwrap_err(),
        ReducerError::InvalidApprovalRejectionNote
    );
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                action(ApprovalDecision::Deny, Some(" \t\n".to_owned()))
            ),
        )
        .unwrap_err(),
        ReducerError::InvalidApprovalRejectionNote
    );
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                action(
                    ApprovalDecision::Deny,
                    Some("x".repeat(MAX_CONTEXT_FRAGMENT_BYTES + 1)),
                ),
            ),
        )
        .unwrap_err(),
        ReducerError::InvalidApprovalRejectionNote
    );

    let note = "Use the read-only command instead.";
    let reduction = reduce(
        &state,
        command(
            &state,
            action(ApprovalDecision::Deny, Some(note.to_owned())),
        ),
    )
    .unwrap();
    assert!(matches!(
        reduction.events(),
        [ReducerEvent::ToolApprovalResolved {
            decision: ApprovalDecision::Deny,
            rejection_note: Some(observed),
            ..
        }] if observed == note
    ));
}

#[test]
fn local_review_projection_has_its_own_lifecycle_without_a_model_attempt() {
    let state = SessionState::new(id!(SessionId, "review-session"));
    let turn_id = id!(TurnId, "review-turn");
    let started = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "worktree (unstaged + untracked)".to_owned(),
        task: "inspect the changed code".to_owned(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["src/lib.rs".to_owned()],
        child_session_id: id!(SessionId, "research-review-child"),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let state = apply(
        &state,
        ReducerAction::StartReview {
            review: started.clone(),
        },
    );
    let turn = state.current_turn().unwrap();
    assert!(turn.is_review());
    assert_eq!(turn.id(), &turn_id);
    assert!(turn.attempts().is_empty());
    assert_eq!(turn.lifecycle(), TurnLifecycle::Active);
    assert!(matches!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "parent-attempt"),
                },
            ),
        ),
        Err(ReducerError::ReviewLifecycleMismatch)
    ));

    let completed = ReviewOutcomeCommittedPayload {
        turn_id: turn_id.clone(),
        outcome: EffectOutcome::Applied,
        result: Some(
            codepursuit_protocol::ToolResult::text(
                "review summary",
                codepursuit_protocol::ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap(),
        ),
    };
    let state = apply(
        &state,
        ReducerAction::CompleteReview {
            review: completed.clone(),
        },
    );
    let turn = state.current_turn().unwrap();
    assert_eq!(
        turn.lifecycle(),
        TurnLifecycle::Terminal(TurnTerminalState::Committed)
    );
    assert_eq!(turn.review().unwrap().started(), &started);
    assert_eq!(turn.review().unwrap().outcome(), Some(&completed));
}

#[test]
fn local_shell_projection_has_no_model_attempt_and_unknown_outcome_requires_recovery() {
    let session = SessionState::new(id!(SessionId, "local-shell-session"));
    let turn_id = id!(TurnId, "local-shell-turn");
    let started = LocalShellStartedPayload {
        turn_id: turn_id.clone(),
        command: "printf user-command".to_owned(),
        scope: LocalShellScope::Workspace,
    };
    let state = apply(
        &session,
        ReducerAction::StartLocalShell {
            shell: started.clone(),
        },
    );
    let turn = state.current_turn().unwrap();
    assert_eq!(turn.local_shell().unwrap().started(), &started);
    assert!(turn.local_shell().unwrap().outcome().is_none());
    assert!(turn.attempts().is_empty());
    assert_eq!(turn.lifecycle(), TurnLifecycle::Active);
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "fake-shell-attempt"),
                },
            ),
        )
        .unwrap_err(),
        ReducerError::LocalShellLifecycleMismatch
    );

    let reduction = reduce(
        &state,
        command(
            &state,
            ReducerAction::CompleteLocalShell {
                shell: LocalShellOutcomeCommittedPayload {
                    turn_id: turn_id.clone(),
                    outcome: EffectOutcome::OutcomeUnknown,
                    result: None,
                },
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        reduction.events(),
        [
            ReducerEvent::LocalShellOutcomeCommitted { .. },
            ReducerEvent::RecoveryRequired
        ]
    ));
    let turn = reduction.state().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::RecoveryRequired));
    assert_eq!(
        turn.local_shell().unwrap().outcome().unwrap().outcome,
        EffectOutcome::OutcomeUnknown
    );
    assert!(turn.attempts().is_empty());
    assert_eq!(
        reduce(
            reduction.state(),
            command(
                reduction.state(),
                ReducerAction::StartTurn {
                    turn_id: id!(TurnId, "shell-after-unknown"),
                },
            ),
        )
        .unwrap_err(),
        ReducerError::TurnRequiresRecovery
    );

    let cancel_state = apply(
        &session,
        ReducerAction::StartLocalShell {
            shell: LocalShellStartedPayload {
                turn_id: id!(TurnId, "cancelled-local-shell"),
                command: "sleep 1".to_owned(),
                scope: LocalShellScope::Host,
            },
        },
    );
    let cancelled = apply(
        &cancel_state,
        ReducerAction::CompleteLocalShell {
            shell: LocalShellOutcomeCommittedPayload {
                turn_id: id!(TurnId, "cancelled-local-shell"),
                outcome: EffectOutcome::Cancelled,
                result: None,
            },
        },
    );
    assert_eq!(
        cancelled.current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Interrupted)
    );
    let next = apply(
        &cancelled,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "ordinary-after-cancelled-shell"),
        },
    );
    assert!(next.current_turn().unwrap().local_shell().is_none());
}

#[test]
fn settled_unknown_review_keeps_evidence_and_allows_the_next_ordinary_turn() {
    let state = SessionState::new(id!(SessionId, "unknown-review-session"));
    let turn_id = id!(TurnId, "unknown-review-turn");
    let started = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "staged".to_owned(),
        task: "inspect staged code".to_owned(),
        scope: "staged".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: Vec::new(),
        child_session_id: id!(SessionId, "research-unknown-child"),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let state = apply(&state, ReducerAction::StartReview { review: started });
    let state = apply(
        &state,
        ReducerAction::CompleteReview {
            review: ReviewOutcomeCommittedPayload {
                turn_id,
                outcome: EffectOutcome::OutcomeUnknown,
                result: None,
            },
        },
    );
    assert_eq!(
        state
            .current_turn()
            .unwrap()
            .review()
            .unwrap()
            .outcome()
            .unwrap()
            .outcome,
        EffectOutcome::OutcomeUnknown
    );
    let state = apply(
        &state,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "ordinary-after-review"),
        },
    );
    assert!(!state.current_turn().unwrap().is_review());
}

#[test]
fn recovery_required_ordinary_turn_cannot_be_replaced_by_local_review() {
    let state = start_turn_and_attempt();
    let state = apply(
        &state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    let state = apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Incomplete,
        },
    );
    let state = apply(&state, ReducerAction::RequestTurnInterrupt);
    let state = apply(&state, ReducerAction::RequireRecovery);
    let review = ReviewStartedPayload {
        turn_id: id!(TurnId, "review-after-recovery"),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "worktree".to_owned(),
        task: "inspect the recovery-required turn".to_owned(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: Vec::new(),
        child_session_id: id!(SessionId, "recovery-review-child"),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };

    assert_eq!(
        reduce(
            &state,
            command(&state, ReducerAction::StartReview { review }),
        )
        .unwrap_err(),
        ReducerError::TurnRequiresRecovery
    );
}

fn ordered_intent(effects: Vec<PlannedEffect>) -> Result<ToolIntent, InvalidToolIntent> {
    ToolIntent::new(
        id!(ToolCallId, "call-ordered"),
        principal(),
        "fixture_tool",
        "{\"fixture\":true}",
        vec!["workspace".to_owned()],
        Vec::new(),
        effects,
    )
}

fn intent_for(tool_call_id: &str, effect_id: &str) -> ToolIntent {
    ToolIntent::new(
        ToolCallId::new(tool_call_id).unwrap(),
        principal(),
        "fixture_tool",
        "{\"fixture\":true}",
        vec!["workspace".to_owned()],
        Vec::new(),
        vec![planned_effect(effect_id)],
    )
    .unwrap()
}

fn hook_intent_for(tool_call_id: &str, effect_id: &str) -> ToolIntent {
    ToolIntent::new(
        ToolCallId::new(tool_call_id).unwrap(),
        ToolPrincipal::new(
            ToolPrincipalKind::Hook,
            "fixture-check",
            WorkspaceId::new("workspace-1").unwrap(),
        )
        .unwrap(),
        "hook.after_edit.v1",
        r#"{"schema_version":1,"event":"after_edit"}"#,
        vec!["workspace:read-only".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new(effect_id).unwrap(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap()
}

#[test]
fn canonical_intent_digest_binds_the_tool_principal() {
    let intent = |kind, principal_id: &str, workspace: &str| {
        ToolIntent::new(
            id!(ToolCallId, "principal-call"),
            ToolPrincipal::new(kind, principal_id, WorkspaceId::new(workspace).unwrap()).unwrap(),
            "read_file",
            r#"{"path":"README.md"}"#,
            vec!["README.md".to_owned()],
            Vec::new(),
            vec![planned_effect("principal-effect")],
        )
        .unwrap()
    };
    let builtin = intent(ToolPrincipalKind::Builtin, "reader", "workspace-1");
    let skill = intent(ToolPrincipalKind::Skill, "reader", "workspace-1");
    let renamed = intent(ToolPrincipalKind::Builtin, "other-reader", "workspace-1");
    let other_workspace = intent(ToolPrincipalKind::Builtin, "reader", "workspace-2");

    assert_ne!(builtin.digest(), skill.digest());
    assert_ne!(builtin.digest(), renamed.digest());
    assert_ne!(builtin.digest(), other_workspace.digest());
}

#[test]
fn local_hook_intent_batch_appends_without_a_provider_proposal() {
    let state = start_turn_and_attempt();
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let source_call_id = id!(ToolCallId, "source-call");
    let source_proposal = ToolProposal::new(
        source_call_id.clone(),
        "workspace.write",
        r#"{"schema_version":1,"path":"answer.py"}"#,
    )
    .unwrap();
    let state = apply(
        &state,
        ReducerAction::RecordProviderBatch {
            continuation_offer: None,
            attempt_id: attempt_id.clone(),
            observation: None,
            assistant_items: Vec::new(),
            proposals: vec![source_proposal],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        },
    );
    let source_intent = intent_for("source-call", "source-effect");
    let state = apply(
        &state,
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: source_intent.clone(),
        },
    );
    let state = apply(
        &state,
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: source_call_id.clone(),
            intent_digest: source_intent.digest().clone(),
            decision: AuthorizationDecision::Denied,
        },
    );
    let state = apply(
        &state,
        ReducerAction::CommitToolOutcome {
            attempt_id: attempt_id.clone(),
            tool_call_id: source_call_id,
            intent_digest: source_intent.digest().clone(),
        },
    );
    let hook = hook_intent_for("hook-call", "hook-effect");
    let reduction = reduce(
        &state,
        command(
            &state,
            ReducerAction::RecordHookIntentBatch {
                attempt_id,
                intents: vec![hook.clone()],
            },
        ),
    )
    .unwrap();

    assert_eq!(reduction.events().len(), 1);
    assert!(matches!(
        reduction.events(),
        [ReducerEvent::HookIntentRecorded { intent, .. }] if intent == &hook
    ));
    let recorded = reduction
        .state()
        .current_attempt()
        .unwrap()
        .tool_calls()
        .last()
        .unwrap();
    assert_eq!(recorded.tool_call_id(), hook.tool_call_id());
    assert_eq!(recorded.proposal().name(), hook.normalized_operation());
    assert_eq!(
        recorded.proposal().finalized_arguments(),
        hook.normalized_arguments()
    );
    assert_eq!(recorded.intent(), Some(&hook));
}

#[test]
fn hook_intent_requires_a_settled_completed_attempt_and_unique_call_id() {
    let state = start_turn_and_attempt();
    let hook = hook_intent_for("hook-call", "hook-effect");
    let error = reduce(
        &state,
        command(
            &state,
            ReducerAction::RecordHookIntentBatch {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
                intents: vec![hook.clone()],
            },
        ),
    )
    .unwrap_err();
    assert_eq!(error, ReducerError::HookIntentAttemptNotSettled);

    let state = start_turn_and_attempt();
    let call_id = id!(ToolCallId, "existing-call");
    let state = apply(
        &state,
        ReducerAction::RecordProviderBatch {
            continuation_offer: None,
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            observation: None,
            assistant_items: Vec::new(),
            proposals: vec![
                ToolProposal::new(call_id.clone(), "workspace.read", r#"{"path":"answer.py"}"#)
                    .unwrap(),
            ],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        },
    );
    let existing_intent = intent_for("existing-call", "existing-effect");
    let state = apply(
        &state,
        ReducerAction::RecordToolIntent {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            intent: existing_intent.clone(),
        },
    );
    let state = apply(
        &state,
        ReducerAction::ResolveToolAuthorization {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            tool_call_id: call_id.clone(),
            intent_digest: existing_intent.digest().clone(),
            decision: AuthorizationDecision::Denied,
        },
    );
    let state = apply(
        &state,
        ReducerAction::CommitToolOutcome {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            tool_call_id: call_id,
            intent_digest: existing_intent.digest().clone(),
        },
    );
    let error = reduce(
        &state,
        command(
            &state,
            ReducerAction::RecordHookIntentBatch {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
                intents: vec![hook_intent_for("existing-call", "hook-effect-2")],
            },
        ),
    )
    .unwrap_err();
    assert_eq!(error, ReducerError::HookIntentIdCollision);
}

fn finish_completed_attempt(state: &SessionState) -> SessionState {
    let state = apply(
        state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Completed,
        },
    )
}

fn settle_interrupted_attempt(state: &SessionState) -> SessionState {
    let state = apply(
        state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Cancelled,
        },
    )
}

fn add_managed_call(
    state: &SessionState,
    suffix: &str,
    target: &str,
    destination: Option<&str>,
    effect_id: EffectId,
    mutation_id: WorkspaceMutationId,
    prepare_mutation: bool,
) -> (SessionState, ManagedMutationRecordV1, ToolIntent) {
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let turn_id = id!(TurnId, "turn-1");
    let tool_call_id = ToolCallId::new(format!("managed-call-{suffix}")).unwrap();
    let workspace_id = id!(WorkspaceId, "workspace-1");
    let proposed = CasBlobReferenceV1::new(
        Sha256Digest::from_bytes([suffix.as_bytes()[0]; 32]),
        1,
        "application/octet-stream",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let source = WorkspaceRelativePathV1::new(target).unwrap();
    let expected_base = if destination.is_some() {
        ExpectedWorkspaceBaseV1::Existing {
            identity: PlatformFileIdentityV1::new(b"move-identity".to_vec()).unwrap(),
            content: proposed.clone(),
        }
    } else {
        ExpectedWorkspaceBaseV1::Absent
    };
    let build_record = |tool_intent| match destination {
        Some(destination) => ManagedMutationRecordV1::new_move(
            mutation_id.clone(),
            workspace_id.clone(),
            source.clone(),
            WorkspaceRelativePathV1::new(destination).unwrap(),
            expected_base.clone(),
            proposed.clone(),
            tool_intent,
        ),
        None => ManagedMutationRecordV1::new(
            mutation_id.clone(),
            workspace_id.clone(),
            source.clone(),
            ManagedMutationOperation::Create,
            expected_base.clone(),
            Some(proposed.clone()),
            None,
            tool_intent,
        ),
    };
    let provisional = build_record(ToolIntentBindingV1::new(
        state.session_id().clone(),
        turn_id.clone(),
        attempt_id.clone(),
        tool_call_id.clone(),
        IntentDigest::new("placeholder").unwrap(),
        effect_id.clone(),
    ))
    .unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "managed-write",
            workspace_id.clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.canonical_intent_arguments(),
        vec!["workspace:workspace-1".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let record = build_record(ToolIntentBindingV1::new(
        state.session_id().clone(),
        turn_id,
        attempt_id.clone(),
        tool_call_id.clone(),
        intent.digest().clone(),
        effect_id.clone(),
    ))
    .unwrap();
    let mut state = apply(
        state,
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(
                tool_call_id.clone(),
                "write_file",
                record.canonical_intent_arguments(),
            )
            .unwrap(),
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
    let approval_id = ApprovalId::new(format!("managed-approval-{suffix}")).unwrap();
    state = apply(
        &state,
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id,
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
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
    if prepare_mutation {
        state = apply(
            &state,
            ReducerAction::PrepareWorkspaceMutation {
                record: Box::new(record.clone()),
            },
        );
    }
    (state, record, intent)
}

#[test]
fn a_rule_change_can_only_stop_an_edit_before_mutation_preparation() {
    let (ready, record, intent) = add_managed_call(
        &start_turn_and_attempt(),
        "rules",
        "pkg/new",
        None,
        id!(EffectId, "rules-effect"),
        id!(WorkspaceMutationId, "rules-edit"),
        false,
    );
    let reject = ReducerAction::RejectStaleManagedEdit {
        attempt_id: record.tool_intent().attempt_id().clone(),
        tool_call_id: intent.tool_call_id().clone(),
        intent_digest: intent.digest().clone(),
    };
    let prepare = ReducerAction::PrepareWorkspaceMutation {
        record: Box::new(record),
    };
    let stopped = apply(&ready, reject.clone());
    assert_eq!(
        reduce(&stopped, command(&stopped, prepare.clone())).unwrap_err(),
        ReducerError::ToolOutcomeAlreadyCommitted
    );
    let prepared = apply(&ready, prepare);
    assert_eq!(
        reduce(&prepared, command(&prepared, reject)).unwrap_err(),
        ReducerError::ManagedMutationAlreadyPrepared
    );
}

fn managed_started_state() -> (SessionState, ManagedMutationRecordV1, ToolIntent) {
    let (state, record, intent) = add_managed_call(
        &start_turn_and_attempt(),
        "one",
        "target.txt",
        None,
        id!(EffectId, "managed-effect-one"),
        id!(WorkspaceMutationId, "managed-mutation-one"),
        true,
    );
    let state = apply(
        &state,
        ReducerAction::StartToolEffect {
            attempt_id: record.tool_intent().attempt_id().clone(),
            tool_call_id: record.tool_intent().tool_call_id().clone(),
            intent_digest: record.tool_intent().intent_digest().clone(),
            effect_id: record.tool_intent().effect_id().clone(),
        },
    );
    (state, record, intent)
}

#[test]
fn identical_state_and_command_produce_an_identical_reduction() {
    let state = SessionState::new(id!(SessionId, "session-1"));
    let command = command(
        &state,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "turn-1"),
        },
    );

    let first = reduce(&state, command.clone()).unwrap();
    let second = reduce(&state, command).unwrap();
    assert_eq!(first, second);
    assert_eq!(state.revision(), Revision(0));
    assert_eq!(first.state().revision(), Revision(1));
    assert!(matches!(first.events(), [ReducerEvent::TurnStarted { .. }]));
    assert!(matches!(
        first.events()[0].durable_event(),
        Some(DurableEvent::TurnStarted(_))
    ));
}

#[test]
fn provider_and_intent_batches_are_each_one_atomic_revision() {
    let state = start_turn_and_attempt();
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let provider = reduce(
        &state,
        command(
            &state,
            ReducerAction::RecordProviderBatch {
                continuation_offer: None,
                attempt_id: attempt_id.clone(),
                observation: None,
                assistant_items: Vec::new(),
                proposals: vec![proposal("call-a"), proposal("call-b")],
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: codepursuit_core::ProviderTerminal::completed(),
            },
        ),
    )
    .unwrap();
    assert_eq!(
        provider.state().revision(),
        Revision(state.revision().0 + 1)
    );
    assert!(matches!(
        provider.events(),
        [
            ReducerEvent::ToolProposalRecorded { proposal: first, .. },
            ReducerEvent::ToolProposalRecorded { proposal: second, .. },
            ReducerEvent::ProviderTerminalDetailRecorded { .. },
            ReducerEvent::ProviderTransportEnded { .. },
            ReducerEvent::ModelAttemptTerminalRecorded {
                outcome: ModelAttemptOutcome::Completed,
                ..
            }
        ] if first.tool_call_id().as_str() == "call-a"
            && second.tool_call_id().as_str() == "call-b"
    ));

    let intents = reduce(
        provider.state(),
        command(
            provider.state(),
            ReducerAction::RecordToolIntentBatch {
                attempt_id,
                intents: vec![
                    intent_for("call-a", "effect-a"),
                    intent_for("call-b", "effect-b"),
                ],
            },
        ),
    )
    .unwrap();
    assert_eq!(
        intents.state().revision(),
        Revision(provider.state().revision().0 + 1)
    );
    assert!(matches!(
        intents.events(),
        [
            ReducerEvent::ToolIntentRecorded { tool_call_id: first, .. },
            ReducerEvent::ToolIntentRecorded { tool_call_id: second, .. }
        ] if first.as_str() == "call-a" && second.as_str() == "call-b"
    ));
}

#[test]
fn atomic_batches_reject_partial_or_reordered_acceptance_without_state_change() {
    let state = start_turn_and_attempt();
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::RecordProviderBatch {
                    continuation_offer: None,
                    attempt_id: attempt_id.clone(),
                    observation: None,
                    assistant_items: Vec::new(),
                    proposals: Vec::new(),
                    usage: Vec::new(),
                    diagnostics: Vec::new(),
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ),
        ),
        Err(ReducerError::ProviderBatchAcceptanceRequired)
    );
    let provider = apply(
        &state,
        ReducerAction::RecordProviderBatch {
            continuation_offer: None,
            attempt_id: attempt_id.clone(),
            observation: None,
            assistant_items: Vec::new(),
            proposals: vec![proposal("call-a"), proposal("call-b")],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        },
    );
    assert_eq!(
        reduce(
            &provider,
            command(
                &provider,
                ReducerAction::RecordToolIntentBatch {
                    attempt_id,
                    intents: vec![
                        intent_for("call-b", "effect-b"),
                        intent_for("call-a", "effect-a")
                    ],
                },
            ),
        ),
        Err(ReducerError::ToolIntentBatchMismatch)
    );
    assert_eq!(
        reduce(
            &provider,
            command(
                &provider,
                ReducerAction::RecordToolIntentBatch {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    intents: vec![intent_for("call-a", "effect-a")],
                },
            ),
        ),
        Err(ReducerError::ToolIntentBatchMismatch)
    );
    assert!(
        provider
            .current_attempt()
            .unwrap()
            .tool_calls()
            .iter()
            .all(|tool_call| tool_call.intent().is_none())
    );
}

#[test]
fn provider_metadata_is_bounded_atomic_and_terminal_detail_matches_the_attempt() {
    let state = start_turn_and_attempt();
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let provisional = codepursuit_core::ProviderUsage::new(
        codepursuit_core::UsageSource::ProviderReported,
        codepursuit_core::UsageFinality::Provisional,
        Some(4),
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let final_usage = codepursuit_core::ProviderUsage::new(
        codepursuit_core::UsageSource::ProviderReported,
        codepursuit_core::UsageFinality::Final,
        Some(4),
        Some(2),
        None,
        None,
        Some(6),
    )
    .unwrap();
    let diagnostic = codepursuit_core::ProviderDiagnostic::new(
        "response.optional.telemetry",
        codepursuit_core::ProviderDiagnosticDisposition::IgnoredOptional,
    )
    .unwrap();
    let reduction = reduce(
        &state,
        command(
            &state,
            ReducerAction::RecordProviderBatch {
                continuation_offer: None,
                attempt_id: attempt_id.clone(),
                observation: None,
                assistant_items: vec![assistant("assistant-metadata")],
                proposals: Vec::new(),
                usage: vec![provisional.clone(), final_usage.clone()],
                diagnostics: vec![diagnostic.clone()],
                terminal: codepursuit_core::ProviderTerminal::completed(),
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        reduction.events(),
        [
            ReducerEvent::AssistantItemCommitted { .. },
            ReducerEvent::ProviderUsageRecorded { .. },
            ReducerEvent::ProviderUsageRecorded { .. },
            ReducerEvent::ProviderDiagnosticRecorded { .. },
            ReducerEvent::ProviderTerminalDetailRecorded { .. },
            ReducerEvent::ProviderTransportEnded { .. },
            ReducerEvent::ModelAttemptTerminalRecorded { .. }
        ]
    ));
    let attempt = reduction.state().current_attempt().unwrap();
    assert_eq!(attempt.usage(), &[provisional.clone(), final_usage.clone()]);
    assert_eq!(attempt.diagnostics(), std::slice::from_ref(&diagnostic));
    assert_eq!(
        attempt.terminal_detail(),
        Some(&codepursuit_core::ProviderTerminal::completed())
    );

    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::RecordProviderBatch {
                    continuation_offer: None,
                    attempt_id,
                    observation: None,
                    assistant_items: vec![assistant("assistant-invalid-usage")],
                    proposals: Vec::new(),
                    usage: vec![
                        codepursuit_core::ProviderUsage::new(
                            codepursuit_core::UsageSource::ProviderReported,
                            codepursuit_core::UsageFinality::Final,
                            Some(1),
                            None,
                            None,
                            None,
                            None,
                        )
                        .unwrap(),
                        codepursuit_core::ProviderUsage::new(
                            codepursuit_core::UsageSource::LocalEstimate,
                            codepursuit_core::UsageFinality::Provisional,
                            Some(2),
                            None,
                            None,
                            None,
                            None,
                        )
                        .unwrap(),
                    ],
                    diagnostics: Vec::new(),
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ),
        ),
        Err(ReducerError::ProviderUsageAfterFinal)
    );

    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::RecordProviderBatch {
                    continuation_offer: None,
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    observation: None,
                    assistant_items: vec![assistant("assistant-too-much-usage")],
                    proposals: Vec::new(),
                    usage: vec![provisional.clone(); 17],
                    diagnostics: Vec::new(),
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ),
        ),
        Err(ReducerError::ProviderUsageLimitExceeded)
    );
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::RecordProviderBatch {
                    continuation_offer: None,
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    observation: None,
                    assistant_items: vec![assistant("assistant-too-many-diagnostics")],
                    proposals: Vec::new(),
                    usage: Vec::new(),
                    diagnostics: vec![diagnostic.clone(); 33],
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ),
        ),
        Err(ReducerError::ProviderDiagnosticLimitExceeded)
    );
    let rejected = codepursuit_core::ProviderDiagnostic::new(
        "response.future_semantic",
        codepursuit_core::ProviderDiagnosticDisposition::RejectedUnsafe,
    )
    .unwrap();
    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::RecordProviderBatch {
                    continuation_offer: None,
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    observation: None,
                    assistant_items: vec![assistant("assistant-unsafe")],
                    proposals: Vec::new(),
                    usage: Vec::new(),
                    diagnostics: vec![rejected],
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ),
        ),
        Err(ReducerError::ProviderBatchUnsafeDiagnostic)
    );

    let detail_state = apply(
        &state,
        ReducerAction::RecordProviderTerminalDetail {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            terminal: codepursuit_core::ProviderTerminal::incomplete("token limit").unwrap(),
        },
    );
    assert_eq!(
        reduce(
            &detail_state,
            command(
                &detail_state,
                ReducerAction::RecordModelAttemptTerminal {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    outcome: ModelAttemptOutcome::Failed,
                },
            ),
        ),
        Err(ReducerError::ProviderTerminalDetailMismatch)
    );
}

#[test]
fn ordered_effects_are_unique_and_only_applied_predecessors_unlock_the_next_effect() {
    assert_eq!(
        ordered_intent(Vec::new()),
        Err(InvalidToolIntent::NoEffects)
    );
    let duplicate = planned_effect("effect-duplicate");
    assert_eq!(
        ordered_intent(vec![duplicate.clone(), duplicate]),
        Err(InvalidToolIntent::DuplicateEffectId)
    );

    let intent =
        ordered_intent(vec![planned_effect("effect-1"), planned_effect("effect-2")]).unwrap();
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let mut state = start_turn_and_attempt();
    state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(
                id!(ToolCallId, "call-ordered"),
                "fixture_tool",
                "{\"fixture\":true}",
            )
            .unwrap(),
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
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
    );
    let approval_id = id!(ApprovalId, "approval-ordered");
    state = apply(
        &state,
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
    );
    state = apply(
        &state,
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            approval_id,
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
    );

    let prepare = |effect_id: &str| ReducerAction::PrepareToolEffect {
        attempt_id: attempt_id.clone(),
        tool_call_id: intent.tool_call_id().clone(),
        intent_digest: intent.digest().clone(),
        effect_id: EffectId::new(effect_id).unwrap(),
    };
    assert_eq!(
        reduce(&state, command(&state, prepare("effect-2"))),
        Err(ReducerError::EffectOrderMismatch)
    );
    state = apply(&state, prepare("effect-1"));
    state = apply(
        &state,
        ReducerAction::StartToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            effect_id: id!(EffectId, "effect-1"),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordToolEffectOutcome {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            effect_id: id!(EffectId, "effect-1"),
            outcome: EffectOutcome::Failed,
            result: None,
        },
    );
    assert_eq!(
        reduce(&state, command(&state, prepare("effect-2"))),
        Err(ReducerError::EffectOrderMismatch)
    );
}

#[test]
fn every_mutation_rejects_a_stale_revision_without_changing_state() {
    let state = SessionState::new(id!(SessionId, "session-1"));
    let stale = ReducerCommand {
        expected_revision: Revision(9),
        action: ReducerAction::StartTurn {
            turn_id: id!(TurnId, "turn-1"),
        },
    };

    assert_eq!(
        reduce(&state, stale),
        Err(ReducerError::RevisionConflict {
            expected: Revision(9),
            actual: Revision(0),
        })
    );
    assert_eq!(state, SessionState::new(id!(SessionId, "session-1")));
}

#[test]
fn transport_assistant_tool_attempt_and_turn_facts_remain_distinct() {
    let state = start_turn_and_attempt();
    let assistant = reduce(
        &state,
        command(
            &state,
            ReducerAction::CommitAssistantItem {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
                item: assistant("assistant-1"),
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        assistant.events(),
        [ReducerEvent::AssistantItemCommitted { .. }]
    ));
    assert!(
        assistant
            .state()
            .current_turn()
            .unwrap()
            .terminal()
            .is_none()
    );
    assert!(
        !assistant
            .state()
            .current_attempt()
            .unwrap()
            .transport_ended()
    );

    let proposal = reduce(
        assistant.state(),
        command(
            assistant.state(),
            ReducerAction::RecordToolProposal {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
                proposal: proposal("call-1"),
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        proposal.events(),
        [ReducerEvent::ToolProposalRecorded { .. }]
    ));

    let transport = reduce(
        proposal.state(),
        command(
            proposal.state(),
            ReducerAction::RecordProviderTransportEnded {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        transport.events(),
        [ReducerEvent::ProviderTransportEnded { .. }]
    ));
    assert!(transport.events()[0].durable_event().is_none());
    assert!(
        transport
            .state()
            .current_turn()
            .unwrap()
            .terminal()
            .is_none()
    );

    let terminal = reduce(
        transport.state(),
        command(
            transport.state(),
            ReducerAction::RecordModelAttemptTerminal {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
                outcome: ModelAttemptOutcome::Completed,
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        terminal.events(),
        [ReducerEvent::ModelAttemptTerminalRecorded { .. }]
    ));
    assert!(
        terminal
            .state()
            .current_turn()
            .unwrap()
            .terminal()
            .is_none()
    );
    assert!(matches!(
        reduce(
            terminal.state(),
            command(terminal.state(), ReducerAction::BeginTurnCommit),
        ),
        Err(ReducerError::UnresolvedToolProposal)
    ));
    assert!(matches!(
        reduce(
            terminal.state(),
            command(
                terminal.state(),
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "attempt-2"),
                },
            ),
        ),
        Err(ReducerError::UnresolvedToolProposal)
    ));
}

#[test]
fn completed_assistant_turn_crosses_the_commit_barrier_before_commit() {
    let state = start_turn_and_attempt();
    let state = apply(
        &state,
        ReducerAction::CommitAssistantItem {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            item: assistant("assistant-1"),
        },
    );
    let state = finish_completed_attempt(&state);

    assert!(matches!(
        reduce(&state, command(&state, ReducerAction::CommitTurn)),
        Err(ReducerError::TurnCommitNotStarted)
    ));

    let committing = reduce(&state, command(&state, ReducerAction::BeginTurnCommit)).unwrap();
    assert_eq!(
        committing.state().current_turn().unwrap().lifecycle(),
        TurnLifecycle::Committing
    );
    assert!(matches!(
        committing.events()[0].durable_event(),
        Some(DurableEvent::TurnCommitStarted(_))
    ));

    let committed = reduce(
        committing.state(),
        command(committing.state(), ReducerAction::CommitTurn),
    )
    .unwrap();
    assert_eq!(
        committed.state().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert!(matches!(
        committed.events()[0].durable_event(),
        Some(DurableEvent::TurnCommitted(_))
    ));
}

#[test]
fn commit_barrier_rejects_new_work_but_allows_honest_terminal_states() {
    for (terminal_action, expected_terminal) in [
        (ReducerAction::InterruptTurn, TurnTerminalState::Interrupted),
        (
            ReducerAction::FailTurn { reason: None },
            TurnTerminalState::Failed,
        ),
        (
            ReducerAction::RequireRecovery,
            TurnTerminalState::RecoveryRequired,
        ),
    ] {
        let state = start_turn_and_attempt();
        let state = apply(
            &state,
            ReducerAction::CommitAssistantItem {
                attempt_id: id!(ModelAttemptId, "attempt-1"),
                item: assistant("assistant-1"),
            },
        );
        let state = finish_completed_attempt(&state);
        let state = apply(&state, ReducerAction::BeginTurnCommit);

        assert!(matches!(
            reduce(
                &state,
                command(
                    &state,
                    ReducerAction::StartModelAttempt {
                        attempt_id: id!(ModelAttemptId, "attempt-2"),
                    },
                ),
            ),
            Err(ReducerError::CommitBarrierCrossed)
        ));

        let terminal = reduce(&state, command(&state, terminal_action)).unwrap();
        assert_eq!(
            terminal.state().current_turn().unwrap().terminal(),
            Some(expected_terminal)
        );
    }
}

#[test]
fn settled_active_tool_cycle_can_compact_without_ending_the_turn() {
    let attempt_id = id!(ModelAttemptId, "attempt-1");
    let call_id = id!(ToolCallId, "call-1");
    let mut state = start_turn_and_attempt();
    state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal("call-1"),
        },
    );
    state = apply(
        &state,
        ReducerAction::CommitToolProposalRejection {
            attempt_id: attempt_id.clone(),
            tool_call_id: call_id,
            message: "invalid arguments".to_owned(),
        },
    );
    state = finish_completed_attempt(&state);

    let reduction = reduce(
        &state,
        command(
            &state,
            ReducerAction::CompactContext {
                summary: ContextSummary::new(
                    codepursuit_protocol::ContextEpoch(1),
                    1,
                    "the rejected call is recorded",
                )
                .unwrap(),
            },
        ),
    )
    .unwrap();
    assert!(matches!(
        reduction.events(),
        [ReducerEvent::ContextCompacted { .. }]
    ));
    assert_eq!(
        reduction.state().current_turn().unwrap().lifecycle(),
        TurnLifecycle::Active
    );
    assert_eq!(
        reduction.state().context_epoch(),
        codepursuit_protocol::ContextEpoch(1)
    );
}

#[test]
fn unsettled_active_tool_cycle_cannot_compact_context() {
    let mut state = start_turn_and_attempt();
    state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            proposal: proposal("call-1"),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    state = apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Completed,
        },
    );

    assert_eq!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::CompactContext {
                    summary: ContextSummary::new(
                        codepursuit_protocol::ContextEpoch(1),
                        1,
                        "must not compact",
                    )
                    .unwrap(),
                },
            ),
        ),
        Err(ReducerError::ContextCompactionNotStable)
    );
}

#[test]
fn attempts_are_append_only_and_only_the_latest_attempt_can_change() {
    let state = finish_completed_attempt(&start_turn_and_attempt());
    let state = apply(
        &state,
        ReducerAction::StartModelAttempt {
            attempt_id: id!(ModelAttemptId, "attempt-2"),
        },
    );
    let turn = state.current_turn().unwrap();
    assert_eq!(turn.attempts().len(), 2);
    assert_eq!(
        turn.attempts()[0].outcome(),
        Some(ModelAttemptOutcome::Completed)
    );

    assert!(matches!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::CommitAssistantItem {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    item: assistant("late-item"),
                },
            ),
        ),
        Err(ReducerError::AttemptNotActive { .. })
    ));
}

#[test]
fn invalid_state_command_combinations_fail_closed() {
    let idle = SessionState::new(id!(SessionId, "session-1"));
    assert!(matches!(
        reduce(&idle, command(&idle, ReducerAction::CommitTurn)),
        Err(ReducerError::NoActiveTurn)
    ));

    let active = start_turn_and_attempt();
    assert!(matches!(
        reduce(
            &active,
            command(
                &active,
                ReducerAction::StartTurn {
                    turn_id: id!(TurnId, "turn-2"),
                },
            ),
        ),
        Err(ReducerError::TurnAlreadyActive)
    ));
    assert!(matches!(
        reduce(
            &active,
            command(
                &active,
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "attempt-2"),
                },
            ),
        ),
        Err(ReducerError::PreviousAttemptStillOpen)
    ));

    let interrupting = apply(&active, ReducerAction::RequestTurnInterrupt);
    assert_eq!(
        interrupting.current_turn().unwrap().lifecycle(),
        TurnLifecycle::Interrupting
    );
    assert!(matches!(
        reduce(
            &interrupting,
            command(&interrupting, ReducerAction::InterruptTurn),
        ),
        Err(ReducerError::InterruptNotSettled)
    ));
    let settled = settle_interrupted_attempt(&interrupting);
    let terminal = apply(&settled, ReducerAction::InterruptTurn);
    assert_eq!(
        terminal.current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Interrupted)
    );
    assert!(matches!(
        reduce(
            &terminal,
            command(
                &terminal,
                ReducerAction::CommitAssistantItem {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    item: assistant("late-item"),
                },
            ),
        ),
        Err(ReducerError::TurnAlreadyTerminal)
    ));
}

#[test]
fn interrupt_cannot_claim_terminal_while_a_tool_proposal_is_unsettled() {
    let state = start_turn_and_attempt();
    let state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            proposal: proposal("unsettled-call"),
        },
    );
    let state = apply(
        &state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    let state = apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Incomplete,
        },
    );
    let interrupting = apply(&state, ReducerAction::RequestTurnInterrupt);

    assert!(matches!(
        reduce(
            &interrupting,
            command(&interrupting, ReducerAction::InterruptTurn),
        ),
        Err(ReducerError::InterruptNotSettled)
    ));
    let recovery = apply(&interrupting, ReducerAction::RequireRecovery);
    assert_eq!(
        recovery.current_turn().unwrap().terminal(),
        Some(TurnTerminalState::RecoveryRequired)
    );
}

#[test]
fn identities_cannot_be_reused_after_the_current_projection_moves_on() {
    let state = start_turn_and_attempt();
    let state = apply(&state, ReducerAction::RequestTurnInterrupt);
    let state = settle_interrupted_attempt(&state);
    let terminal = apply(&state, ReducerAction::InterruptTurn);

    assert!(matches!(
        reduce(
            &terminal,
            command(
                &terminal,
                ReducerAction::StartTurn {
                    turn_id: id!(TurnId, "turn-1"),
                },
            ),
        ),
        Err(ReducerError::DuplicateTurnId)
    ));

    let next_turn = apply(
        &terminal,
        ReducerAction::StartTurn {
            turn_id: id!(TurnId, "turn-2"),
        },
    );
    assert!(matches!(
        reduce(
            &next_turn,
            command(
                &next_turn,
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                },
            ),
        ),
        Err(ReducerError::DuplicateAttemptId)
    ));
}

#[test]
fn an_attempt_accepts_distinct_final_assistant_items_and_rejects_duplicate_identity() {
    let state = start_turn_and_attempt();
    let with_item = apply(
        &state,
        ReducerAction::CommitAssistantItem {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            item: assistant("assistant-1"),
        },
    );
    let with_second_item = apply(
        &with_item,
        ReducerAction::CommitAssistantItem {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            item: assistant("assistant-2"),
        },
    );
    assert!(matches!(
        reduce(
            &with_second_item,
            command(
                &with_second_item,
                ReducerAction::CommitAssistantItem {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    item: assistant("assistant-2"),
                },
            ),
        ),
        Err(ReducerError::AssistantItemAlreadyCommitted)
    ));

    let transport_ended = apply(
        &with_second_item,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    assert!(matches!(
        reduce(
            &transport_ended,
            command(
                &transport_ended,
                ReducerAction::RecordToolProposal {
                    attempt_id: id!(ModelAttemptId, "attempt-1"),
                    proposal: proposal("late-call"),
                },
            ),
        ),
        Err(ReducerError::AttemptClosedForItems)
    ));
}

#[test]
fn an_unknown_prior_attempt_cannot_be_hidden_by_a_later_success() {
    let state = start_turn_and_attempt();
    let state = apply(
        &state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    let state = apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::OutcomeUnknown,
        },
    );
    assert!(matches!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "attempt-2"),
                },
            ),
        ),
        Err(ReducerError::UnresolvedOutcomeUnknown)
    ));
    assert!(matches!(
        reduce(&state, command(&state, ReducerAction::BeginTurnCommit)),
        Err(ReducerError::UnresolvedOutcomeUnknown)
    ));
}

#[test]
fn an_unresolved_prior_tool_proposal_cannot_be_hidden_by_a_later_success() {
    let state = start_turn_and_attempt();
    let state = apply(
        &state,
        ReducerAction::RecordToolProposal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            proposal: proposal("call-1"),
        },
    );
    let state = apply(
        &state,
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
        },
    );
    let state = apply(
        &state,
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id: id!(ModelAttemptId, "attempt-1"),
            outcome: ModelAttemptOutcome::Incomplete,
        },
    );
    assert!(matches!(
        reduce(
            &state,
            command(
                &state,
                ReducerAction::StartModelAttempt {
                    attempt_id: id!(ModelAttemptId, "attempt-2"),
                },
            ),
        ),
        Err(ReducerError::UnresolvedToolProposal)
    ));
    assert!(matches!(
        reduce(&state, command(&state, ReducerAction::BeginTurnCommit)),
        Err(ReducerError::UnresolvedToolProposal)
    ));
}

#[test]
fn managed_mutation_settlement_is_durable_and_gates_the_exact_effect_outcome() {
    let (started, record, _) = managed_started_state();
    assert_eq!(
        started.managed_mutation_status(record.mutation_id()),
        Some(ManagedMutationStatus::Prepared)
    );
    let effect_outcome = |outcome| ReducerAction::RecordToolEffectOutcome {
        attempt_id: record.tool_intent().attempt_id().clone(),
        tool_call_id: record.tool_intent().tool_call_id().clone(),
        intent_digest: record.tool_intent().intent_digest().clone(),
        effect_id: record.tool_intent().effect_id().clone(),
        outcome,
        result: None,
    };
    assert_eq!(
        reduce(
            &started,
            command(&started, effect_outcome(EffectOutcome::Applied))
        ),
        Err(ReducerError::ManagedMutationNotFinalized)
    );
    assert_eq!(
        reduce(
            &started,
            command(&started, effect_outcome(EffectOutcome::Failed))
        ),
        Err(ReducerError::ManagedMutationSettlementMismatch)
    );

    let conflict_reason = ManagedMutationConflictReason::ExpectedBaseChanged;
    let conflicted = apply(
        &started,
        ReducerAction::RecordWorkspaceMutationConflict {
            mutation_id: record.mutation_id().clone(),
            reason: conflict_reason,
        },
    );
    assert_eq!(
        conflicted.managed_mutation_settlement(record.mutation_id()),
        Some(ManagedMutationSettlement::Conflict(conflict_reason))
    );
    let failed = apply(&conflicted, effect_outcome(EffectOutcome::Failed));
    assert!(matches!(
        reduce(
            &failed,
            command(
                &failed,
                ReducerAction::RecordWorkspaceMutationApplied {
                    mutation_id: record.mutation_id().clone(),
                }
            )
        ),
        Err(ReducerError::ManagedMutationNotPrepared)
    ));

    let (started, record, _) = managed_started_state();
    let recovery_reason = ManagedMutationRecoveryReason::DirectoryDurabilityUnknown;
    let recovery = apply(
        &started,
        ReducerAction::RequireWorkspaceMutationRecovery {
            mutation_id: record.mutation_id().clone(),
            reason: recovery_reason,
        },
    );
    assert_eq!(
        recovery.managed_mutation_settlement(record.mutation_id()),
        Some(ManagedMutationSettlement::RecoveryRequired(recovery_reason))
    );
    let unknown = apply(
        &recovery,
        ReducerAction::RecordToolEffectOutcome {
            attempt_id: record.tool_intent().attempt_id().clone(),
            tool_call_id: record.tool_intent().tool_call_id().clone(),
            intent_digest: record.tool_intent().intent_digest().clone(),
            effect_id: record.tool_intent().effect_id().clone(),
            outcome: EffectOutcome::OutcomeUnknown,
            result: None,
        },
    );
    assert_eq!(
        unknown.managed_mutation_status(record.mutation_id()),
        Some(ManagedMutationStatus::RecoveryRequired)
    );

    let (started, record, _) = managed_started_state();
    let applied = apply(
        &started,
        ReducerAction::RecordWorkspaceMutationApplied {
            mutation_id: record.mutation_id().clone(),
        },
    );
    assert!(matches!(
        reduce(
            &applied,
            command(
                &applied,
                ReducerAction::RecordWorkspaceMutationConflict {
                    mutation_id: record.mutation_id().clone(),
                    reason: conflict_reason,
                }
            )
        ),
        Err(ReducerError::ManagedMutationAlreadySettled)
    ));
    let finalized = apply(
        &applied,
        ReducerAction::FinalizeWorkspaceMutation {
            mutation_id: record.mutation_id().clone(),
        },
    );
    let applied_effect = apply(
        &finalized,
        ReducerAction::RecordToolEffectOutcome {
            attempt_id: record.tool_intent().attempt_id().clone(),
            tool_call_id: record.tool_intent().tool_call_id().clone(),
            intent_digest: record.tool_intent().intent_digest().clone(),
            effect_id: record.tool_intent().effect_id().clone(),
            outcome: EffectOutcome::Applied,
            result: None,
        },
    );
    assert_eq!(
        applied_effect.managed_mutation_status(record.mutation_id()),
        Some(ManagedMutationStatus::Finalized)
    );
}

#[test]
fn a_managed_target_stays_exclusive_until_its_prior_mutation_is_finalized() {
    let target = "target.txt";
    for (label, first) in [
        ("prepared", managed_started_state().0),
        ("applied", {
            let (state, record, _) = managed_started_state();
            apply(
                &state,
                ReducerAction::RecordWorkspaceMutationApplied {
                    mutation_id: record.mutation_id().clone(),
                },
            )
        }),
        ("conflict", {
            let (state, record, _) = managed_started_state();
            apply(
                &state,
                ReducerAction::RecordWorkspaceMutationConflict {
                    mutation_id: record.mutation_id().clone(),
                    reason: ManagedMutationConflictReason::ExpectedBaseChanged,
                },
            )
        }),
        ("recovery", {
            let (state, record, _) = managed_started_state();
            apply(
                &state,
                ReducerAction::RequireWorkspaceMutationRecovery {
                    mutation_id: record.mutation_id().clone(),
                    reason: ManagedMutationRecoveryReason::NamespaceChanged,
                },
            )
        }),
    ] {
        let (candidate, second, _) = add_managed_call(
            &first,
            label,
            target,
            None,
            EffectId::new(format!("effect-{label}")).unwrap(),
            WorkspaceMutationId::new(format!("mutation-{label}")).unwrap(),
            false,
        );
        assert_eq!(
            reduce(
                &candidate,
                command(
                    &candidate,
                    ReducerAction::PrepareWorkspaceMutation {
                        record: Box::new(second),
                    }
                )
            ),
            Err(ReducerError::ManagedMutationTargetBusy),
            "{label}"
        );
    }

    let (candidate, move_record, _) = add_managed_call(
        &managed_started_state().0,
        "destination-overlap",
        "source.txt",
        Some("target.txt"),
        id!(EffectId, "effect-destination-overlap"),
        id!(WorkspaceMutationId, "mutation-destination-overlap"),
        false,
    );
    assert_eq!(
        reduce(
            &candidate,
            command(
                &candidate,
                ReducerAction::PrepareWorkspaceMutation {
                    record: Box::new(move_record),
                }
            )
        ),
        Err(ReducerError::ManagedMutationTargetBusy)
    );

    let (state, first, _) = managed_started_state();
    let state = apply(
        &state,
        ReducerAction::RecordWorkspaceMutationApplied {
            mutation_id: first.mutation_id().clone(),
        },
    );
    let finalized = apply(
        &state,
        ReducerAction::FinalizeWorkspaceMutation {
            mutation_id: first.mutation_id().clone(),
        },
    );
    let (candidate, second, _) = add_managed_call(
        &finalized,
        "after-finalized",
        "target.txt",
        None,
        id!(EffectId, "effect-after-finalized"),
        id!(WorkspaceMutationId, "mutation-after-finalized"),
        false,
    );
    assert!(
        reduce(
            &candidate,
            command(
                &candidate,
                ReducerAction::PrepareWorkspaceMutation {
                    record: Box::new(second),
                }
            )
        )
        .is_ok()
    );
}
