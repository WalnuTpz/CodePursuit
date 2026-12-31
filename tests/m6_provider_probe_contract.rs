use codepursuit::{
    ProviderProbeCheck, ProviderProbeCheckStatus, ProviderProbeEvidenceClass,
    ProviderProbeFailureClass, ProviderProbeTerminalOutcome, ProviderProbeVerification,
    run_provider_probe,
};
use codepursuit_core::{
    AccountProfileIdentity, ContextFragmentContent, ProviderApiSurfaceV1,
    ProviderCancellationOutcome, ProviderEndpointV1, ProviderEvent, ProviderFailureClass,
    ProviderKind, ProviderModelIdentity, ProviderPort, ProviderRequest, ProviderTargetV1,
    ProviderTerminal, ProviderTransportOptionsFingerprint, ProviderUsage, RuntimePortError,
    RuntimePortErrorKind, SafeProviderError, TASK_PLAN_OPERATION, UsageFinality, UsageSource,
};
use codepursuit_protocol::{
    AssistantItemId, EffectOutcome, ModelAttemptId, ToolCallId, WorkspaceId,
};
use codepursuit_providers::{
    AnthropicMessagesAdapter, ChatCompletionsAdapter, ChatCompletionsDialect, CredentialBroker,
    CredentialLease, HttpProviderPort, HttpTransport, NativeProviderAdapter, NativeTransportEnd,
    WorkspaceEgressGrant,
};
use std::collections::VecDeque;

const PLAN_ARGUMENTS: &str = r#"{"schema_version":1,"explanation":null,"steps":[{"description":"provider probe","status":"completed"}]}"#;

struct ScriptedProvider {
    exchanges: VecDeque<Vec<ProviderEvent>>,
    requests: Vec<ProviderRequest>,
    error: Option<RuntimePortError>,
}

impl ScriptedProvider {
    fn new(exchanges: Vec<Vec<ProviderEvent>>) -> Self {
        Self {
            exchanges: exchanges.into(),
            requests: Vec::new(),
            error: None,
        }
    }
}

impl ProviderPort for ScriptedProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.requests.push(request);
        self.exchanges.pop_front().ok_or_else(|| {
            self.error
                .take()
                .unwrap_or_else(|| RuntimePortError::new("Provider probe fixture is exhausted"))
        })
    }

    fn cancel(
        &mut self,
        _attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

fn target() -> ProviderTargetV1 {
    target_for("fixture", "responses")
}

fn target_for(kind: &str, surface: &str) -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new(kind).unwrap(),
        ProviderEndpointV1::new(
            "https://probe.fixture.invalid",
            "/v1",
            "probe-destination-v1",
        )
        .unwrap(),
        AccountProfileIdentity::profile("probe-fixture-profile").unwrap(),
        ProviderApiSurfaceV1::new(surface, "2026-08-24").unwrap(),
        ProviderModelIdentity::new("probe-fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("probe-transport-v1").unwrap(),
    )
}

fn loopback_target() -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new("custom").unwrap(),
        ProviderEndpointV1::new(
            "http://127.0.0.1:11434",
            "/v1",
            "loopback-probe-destination-v1",
        )
        .unwrap(),
        AccountProfileIdentity::Anonymous,
        ProviderApiSurfaceV1::new("chat_completions", "fixture").unwrap(),
        ProviderModelIdentity::new("loopback-probe-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("loopback-probe-transport-v1").unwrap(),
    )
}

fn attempt(value: &str) -> ModelAttemptId {
    ModelAttemptId::new(value).unwrap()
}

fn final_usage(attempt_id: &ModelAttemptId) -> ProviderEvent {
    ProviderEvent::UsageObserved {
        attempt_id: attempt_id.clone(),
        usage: ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(4),
            Some(2),
            None,
            None,
            Some(6),
        )
        .unwrap(),
    }
}

fn completed_assistant(attempt_id: ModelAttemptId, text: &str) -> Vec<ProviderEvent> {
    let item = AssistantItemId::new(format!("{}-assistant", attempt_id.as_str())).unwrap();
    vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item.clone(),
            fragment: text.to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item.clone(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![item],
            tool_call_ids: Vec::new(),
        },
        final_usage(&attempt_id),
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id,
            terminal: ProviderTerminal::completed(),
        },
    ]
}

fn completed_tool(attempt_id: ModelAttemptId) -> Vec<ProviderEvent> {
    let tool_call_id = ToolCallId::new("provider-probe-plan-call").unwrap();
    vec![
        ProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            name: TASK_PLAN_OPERATION.to_owned(),
        },
        ProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: PLAN_ARGUMENTS.to_owned(),
        },
        ProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            arguments: PLAN_ARGUMENTS.to_owned(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: vec![tool_call_id],
        },
        final_usage(&attempt_id),
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id,
            terminal: ProviderTerminal::completed(),
        },
    ]
}

fn classified_error(attempt_id: ModelAttemptId) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id,
            terminal: ProviderTerminal::failed(
                SafeProviderError::new(
                    ProviderFailureClass::Authentication,
                    "credential-code-canary",
                    "credential-message-canary",
                )
                .unwrap(),
            ),
        },
    ]
}

fn check<'a>(checks: &'a [ProviderProbeCheck], name: &str) -> &'a ProviderProbeCheck {
    checks.iter().find(|check| check.name == name).unwrap()
}

fn assert_not_run(check: &ProviderProbeCheck) {
    assert_eq!(check.status, ProviderProbeCheckStatus::NotRun, "{check:?}");
    assert_eq!(check.terminal, None);
    assert_eq!(check.failure_class, None);
    assert!(!check.provider_final_usage_observed);
}

fn successful_exchanges() -> Vec<Vec<ProviderEvent>> {
    vec![
        completed_assistant(
            attempt("provider-probe-basic-attempt"),
            "basic-model-text-canary",
        ),
        completed_tool(attempt("provider-probe-tool-attempt")),
        completed_assistant(
            attempt("provider-probe-continuation-attempt"),
            "continuation-model-text-canary",
        ),
    ]
}

#[test]
fn scripted_probe_verifies_live_contract_without_exporting_provider_payloads() {
    let mut provider = ScriptedProvider::new(successful_exchanges());
    let mut error_provider = ScriptedProvider::new(vec![classified_error(attempt(
        "provider-probe-error-attempt",
    ))]);

    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut error_provider,
        ProviderProbeEvidenceClass::Fixture,
        1_777_777_777_000,
    );

    assert_eq!(report.schema_version, 1);
    assert_eq!(report.observed_at_unix_ms, 1_777_777_777_000);
    assert_eq!(report.evidence_class, ProviderProbeEvidenceClass::Fixture);
    assert_eq!(report.verification, ProviderProbeVerification::Passed);
    assert!(report.passed());
    assert_eq!(report.checks.len(), 11);
    for name in [
        "basic_completion",
        "complete_tool_proposal",
        "canonical_replay_continuation",
        "provider_usage",
        "terminal_classification",
        "error_classification",
    ] {
        assert_eq!(
            check(&report.checks, name).status,
            ProviderProbeCheckStatus::Passed,
            "{name}"
        );
    }
    assert_eq!(
        check(&report.checks, "error_classification").failure_class,
        Some(ProviderProbeFailureClass::Authentication)
    );
    for name in [
        "native_continuation",
        "cancellation",
        "image_input",
        "thinking_configuration",
        "streaming_text",
    ] {
        assert_not_run(check(&report.checks, name));
    }

    assert_eq!(provider.requests.len(), 3);
    assert!(matches!(
        provider.requests[0],
        ProviderRequest::Start { .. }
    ));
    assert!(matches!(
        provider.requests[1],
        ProviderRequest::Start { .. }
    ));
    let ProviderRequest::Continue { context, .. } = &provider.requests[2] else {
        panic!("the third request must be canonical replay continuation");
    };
    assert!(context.fragments().iter().any(|fragment| {
        matches!(
            fragment.content(),
            ContextFragmentContent::ToolCall {
                operation,
                arguments,
                ..
            } if operation == TASK_PLAN_OPERATION && arguments == PLAN_ARGUMENTS
        )
    }));
    assert!(context.fragments().iter().any(|fragment| {
        matches!(
            fragment.content(),
            ContextFragmentContent::ToolOutcome {
                outcome: codepursuit_protocol::CanonicalToolOutcome::Effect(effect),
                ..
            } if effect.outcome == EffectOutcome::Applied
        )
    }));
    assert_eq!(error_provider.requests.len(), 1);

    let json = serde_json::to_string(&report).unwrap();
    for secret in [
        "basic-model-text-canary",
        "continuation-model-text-canary",
        PLAN_ARGUMENTS,
        "credential-code-canary",
        "credential-message-canary",
    ] {
        assert!(!json.contains(secret), "report leaked {secret}");
    }
}

#[test]
fn canonical_replay_does_not_verify_native_continuation_on_any_surface() {
    for (kind, surface) in [
        ("gemini", "generate_content"),
        ("openai", "responses"),
        ("anthropic", "messages"),
        ("deepseek", "chat_completions"),
        ("custom", "chat_completions"),
    ] {
        let mut provider = ScriptedProvider::new(successful_exchanges());
        let mut error_provider = ScriptedProvider::new(vec![classified_error(attempt(
            "provider-probe-error-attempt",
        ))]);
        let report = run_provider_probe(
            &target_for(kind, surface),
            &mut provider,
            &mut error_provider,
            ProviderProbeEvidenceClass::Fixture,
            7,
        );
        assert_eq!(report.target.provider_kind, kind);
        assert_eq!(report.target.api_surface, surface);
        assert_eq!(
            check(&report.checks, "native_continuation").status,
            ProviderProbeCheckStatus::NotRun,
            "{kind}"
        );
        assert_eq!(
            check(&report.checks, "canonical_replay_continuation").status,
            ProviderProbeCheckStatus::Passed,
            "{kind}"
        );
        assert_eq!(provider.requests.len(), 3);
        assert_eq!(error_provider.requests.len(), 1);
    }
}

#[test]
fn loopback_probe_does_not_send_a_bad_key_request_or_claim_authentication_classification() {
    let mut provider = ScriptedProvider::new(successful_exchanges());
    let mut error_provider = ScriptedProvider::new(vec![classified_error(attempt(
        "provider-probe-error-attempt",
    ))]);

    let report = run_provider_probe(
        &loopback_target(),
        &mut provider,
        &mut error_provider,
        ProviderProbeEvidenceClass::Fixture,
        3,
    );

    assert_eq!(report.verification, ProviderProbeVerification::Passed);
    assert!(report.passed());
    for name in [
        "basic_completion",
        "complete_tool_proposal",
        "canonical_replay_continuation",
        "provider_usage",
        "terminal_classification",
    ] {
        assert_eq!(
            check(&report.checks, name).status,
            ProviderProbeCheckStatus::Passed,
            "{name}"
        );
    }
    assert_not_run(check(&report.checks, "error_classification"));
    assert_eq!(provider.requests.len(), 3);
    assert!(error_provider.requests.is_empty());
}

#[test]
fn incomplete_tool_proposal_fails_without_attempting_continuation() {
    let tool_attempt = attempt("provider-probe-tool-attempt");
    let tool_call_id = ToolCallId::new("provider-probe-incomplete-plan").unwrap();
    let incomplete_tool = vec![
        ProviderEvent::ToolCallStarted {
            attempt_id: tool_attempt.clone(),
            tool_call_id: tool_call_id.clone(),
            name: TASK_PLAN_OPERATION.to_owned(),
        },
        ProviderEvent::ToolArgumentsDelta {
            attempt_id: tool_attempt.clone(),
            tool_call_id,
            fragment: PLAN_ARGUMENTS.to_owned(),
        },
        ProviderEvent::TransportEnded {
            attempt_id: tool_attempt.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: tool_attempt,
            terminal: ProviderTerminal::completed(),
        },
    ];
    let mut provider = ScriptedProvider::new(vec![
        completed_assistant(attempt("provider-probe-basic-attempt"), "basic completion"),
        incomplete_tool,
    ]);
    let mut error_provider = ScriptedProvider::new(vec![classified_error(attempt(
        "provider-probe-error-attempt",
    ))]);

    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut error_provider,
        ProviderProbeEvidenceClass::Fixture,
        1,
    );

    assert_eq!(report.verification, ProviderProbeVerification::Failed);
    assert_eq!(
        check(&report.checks, "complete_tool_proposal").status,
        ProviderProbeCheckStatus::Failed
    );
    assert_eq!(
        check(&report.checks, "canonical_replay_continuation").status,
        ProviderProbeCheckStatus::NotRun
    );
    assert_eq!(provider.requests.len(), 2);
    assert!(error_provider.requests.is_empty());
    assert_not_run(check(&report.checks, "error_classification"));
}

#[test]
fn provider_port_error_is_classified_without_exposing_its_detail() {
    let mut provider = ScriptedProvider::new(Vec::new());
    let mut error_provider = ScriptedProvider::new(Vec::new());

    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut error_provider,
        ProviderProbeEvidenceClass::Fixture,
        2,
    );

    assert_eq!(report.verification, ProviderProbeVerification::Failed);
    assert_eq!(
        check(&report.checks, "basic_completion").failure_class,
        Some(ProviderProbeFailureClass::ProviderError)
    );
    assert_not_run(check(&report.checks, "error_classification"));
    assert!(error_provider.requests.is_empty());
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("Provider probe fixture is exhausted")
    );
}

#[test]
fn only_final_usage_from_a_primary_request_counts() {
    for final_on_tool in [false, true] {
        let mut exchanges = successful_exchanges();
        for (index, events) in exchanges.iter_mut().enumerate() {
            if index != 1 || !final_on_tool {
                for event in events {
                    if let ProviderEvent::UsageObserved { usage, .. } = event {
                        *usage = ProviderUsage::new(
                            UsageSource::ProviderReported,
                            UsageFinality::Provisional,
                            Some(4),
                            None,
                            None,
                            None,
                            None,
                        )
                        .unwrap();
                    }
                }
            }
        }
        let mut provider = ScriptedProvider::new(exchanges);
        let error_id = attempt("provider-probe-error-attempt");
        let mut error = classified_error(error_id.clone());
        error.insert(0, final_usage(&error_id));
        let mut errors = ScriptedProvider::new(vec![error]);
        let report = run_provider_probe(
            &target(),
            &mut provider,
            &mut errors,
            ProviderProbeEvidenceClass::Fixture,
            4,
        );
        let usage = check(&report.checks, "provider_usage");
        assert_eq!(report.passed(), final_on_tool);
        assert_eq!(usage.provider_final_usage_observed, final_on_tool);
        assert_eq!(
            usage.status,
            if final_on_tool {
                ProviderProbeCheckStatus::Passed
            } else {
                ProviderProbeCheckStatus::Failed
            }
        );
        assert!(!check(&report.checks, "basic_completion").provider_final_usage_observed);
        assert!(check(&report.checks, "error_classification").provider_final_usage_observed);
    }
}

struct RevokedCredential;
impl CredentialBroker for RevokedCredential {
    fn lease(&mut self, _: &ProviderTargetV1) -> Option<CredentialLease> {
        None
    }
}

#[test]
fn credential_or_egress_revocation_stops_the_probe_before_the_next_request() {
    let target = target_for("custom", "chat_completions");
    let workspace = WorkspaceId::new("probe-fixture").unwrap();
    for expires_at in [0, u64::MAX] {
        let mut http = HttpProviderPort::new(
            workspace.clone(),
            target.clone(),
            Box::new(
                ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom)
                    .unwrap(),
            ),
            HttpTransport::new(&target).unwrap(),
            WorkspaceEgressGrant::new(workspace.clone(), target.clone(), expires_at),
            Box::new(RevokedCredential),
        );
        let blocked = http.check_successor_request_ready().unwrap_err();
        assert_eq!(
            blocked.kind(),
            &RuntimePortErrorKind::ProviderDispatchNotStarted
        );
        for (index, name) in [
            "basic_completion",
            "complete_tool_proposal",
            "canonical_replay_continuation",
            "error_classification",
        ]
        .into_iter()
        .enumerate()
        {
            let mut provider =
                ScriptedProvider::new(successful_exchanges().into_iter().take(index).collect());
            let mut error_provider = ScriptedProvider::new(Vec::new());
            if index == 3 {
                error_provider.error = Some(blocked.clone());
            } else {
                provider.error = Some(blocked.clone());
            }
            let report = run_provider_probe(
                &target,
                &mut provider,
                &mut error_provider,
                ProviderProbeEvidenceClass::Fixture,
                9,
            );
            assert!(!report.passed());
            assert_not_run(check(&report.checks, name));
            assert_not_run(check(&report.checks, "error_classification"));
            assert_eq!(provider.requests.len(), (index + 1).min(3));
            assert_eq!(error_provider.requests.len(), usize::from(index == 3));
            if index == 0 {
                assert_eq!(
                    report.verification,
                    ProviderProbeVerification::VerificationBlocked
                );
                assert_eq!(report.evidence_class, ProviderProbeEvidenceClass::NotRun);
                assert_eq!(report.checks.len(), 11);
                report.checks.iter().for_each(assert_not_run);
            } else {
                assert_eq!(report.evidence_class, ProviderProbeEvidenceClass::Fixture);
                assert_eq!(
                    check(&report.checks, "provider_usage").status,
                    ProviderProbeCheckStatus::Passed
                );
                assert_eq!(
                    check(&report.checks, "terminal_classification").status,
                    ProviderProbeCheckStatus::Passed
                );
            }
        }
    }
}

#[test]
fn not_dispatched_terminal_does_not_count_as_a_live_probe() {
    let id = attempt("provider-probe-basic-attempt");
    let mut provider = ScriptedProvider::new(vec![vec![
        ProviderEvent::TransportEnded {
            attempt_id: id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: id,
            terminal: ProviderTerminal::not_dispatched(),
        },
    ]]);
    let mut errors = ScriptedProvider::new(Vec::new());
    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut errors,
        ProviderProbeEvidenceClass::LiveProbe,
        12,
    );
    assert_eq!(report.evidence_class, ProviderProbeEvidenceClass::NotRun);
    assert_eq!(
        report.verification,
        ProviderProbeVerification::VerificationBlocked
    );
    report.checks.iter().for_each(assert_not_run);
    assert!(errors.requests.is_empty());
}

#[test]
fn a_failed_error_injection_cannot_turn_a_local_port_error_into_service_evidence() {
    let mut provider = ScriptedProvider::new(successful_exchanges());
    let mut errors = ScriptedProvider::new(Vec::new());
    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut errors,
        ProviderProbeEvidenceClass::Fixture,
        5,
    );
    assert_eq!(errors.requests.len(), 1);
    assert_eq!(
        check(&report.checks, "error_classification").status,
        ProviderProbeCheckStatus::Failed
    );
    assert!(!report.passed());
}

fn service_error(
    index: usize,
    code: &str,
    class: ProviderProbeFailureClass,
    status: ProviderProbeCheckStatus,
) {
    let target = target_for("custom", "chat_completions");
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let mut exchanges = successful_exchanges();
    let body =
        format!("data: {{\"error\":{{\"code\":\"{code}\",\"message\":\"failure-canary\"}}}}\n\n");
    exchanges[index] = adapter.normalize(
        exchanges[index][0].attempt_id(),
        &[body.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    let mut provider = ScriptedProvider::new(exchanges);
    let mut errors = ScriptedProvider::new(Vec::new());
    let report = run_provider_probe(
        &target,
        &mut provider,
        &mut errors,
        ProviderProbeEvidenceClass::Fixture,
        6,
    );
    assert_eq!(report.verification, ProviderProbeVerification::Failed);
    assert_eq!(provider.requests.len(), index + 1);
    assert!(errors.requests.is_empty(), "{code}");
    let failed = &report.checks[index];
    assert_eq!(failed.status, status);
    assert_eq!(failed.terminal, Some(ProviderProbeTerminalOutcome::Failed));
    assert_eq!(failed.failure_class, Some(class));
    let classified = check(&report.checks, "error_classification");
    assert_eq!(classified.status, ProviderProbeCheckStatus::Passed);
    assert_eq!(classified.failure_class, Some(class));
    if index == 0 {
        assert_not_run(check(&report.checks, "provider_usage"));
    }
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("failure-canary")
    );
}

#[test]
fn service_authentication_failure_stops_the_probe() {
    for index in [1, 0] {
        service_error(
            index,
            "invalid_api_key",
            ProviderProbeFailureClass::Authentication,
            ProviderProbeCheckStatus::Failed,
        );
    }
}

#[test]
fn quota_exhaustion_after_replay_prevents_an_extra_error_request() {
    service_error(
        2,
        "insufficient_quota",
        ProviderProbeFailureClass::QuotaOrBilling,
        ProviderProbeCheckStatus::Failed,
    );
}

#[test]
fn a_service_capability_rejection_only_marks_the_corresponding_step_unsupported() {
    service_error(
        1,
        "unsupported_capability",
        ProviderProbeFailureClass::UnsupportedCapability,
        ProviderProbeCheckStatus::Unsupported,
    );
}

#[test]
fn messages_explicit_unsupported_is_distinct_from_pause_turn() {
    let target = target_for("anthropic", "messages");
    let messages = AnthropicMessagesAdapter::new(target.clone()).unwrap();
    let mut exchanges = successful_exchanges();
    exchanges[1] = messages.normalize(
        &attempt("provider-probe-tool-attempt"),
        &[br#"event: error
data: {"type":"error","error":{"type":"unsupported_capability","message":"unsupported"}}

"#
        .to_vec()],
        NativeTransportEnd::CleanEof,
    );
    let mut provider = ScriptedProvider::new(exchanges);
    let mut errors = ScriptedProvider::new(Vec::new());
    let report = run_provider_probe(
        &target,
        &mut provider,
        &mut errors,
        ProviderProbeEvidenceClass::Fixture,
        8,
    );
    assert_eq!(
        check(&report.checks, "complete_tool_proposal").status,
        ProviderProbeCheckStatus::Unsupported
    );
    assert_not_run(check(&report.checks, "canonical_replay_continuation"));
    assert_eq!(provider.requests.len(), 2);
    assert!(errors.requests.is_empty());
}

#[test]
fn model_mismatch_and_anthropic_pause_are_not_service_capability_declarations() {
    let id = attempt("provider-probe-tool-attempt");
    let chat_target = target_for("custom", "chat_completions");
    let chat =
        ChatCompletionsAdapter::new(chat_target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let mismatch = chat.normalize(
        &id,
        &[b"data: {\"id\":\"s1\",\"model\":\"different-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_vec()],
        NativeTransportEnd::CleanEof,
    );
    let messages_target = target_for("anthropic", "messages");
    let messages = AnthropicMessagesAdapter::new(messages_target.clone()).unwrap();
    let paused = messages.normalize(
        &id,
        &[br#"event: message_start
data: {"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","content":[],"model":"probe-fixture-model","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"pause_turn"},"usage":{"output_tokens":3}}

event: message_stop
data: {"type":"message_stop"}

"#.to_vec()],
        NativeTransportEnd::CleanEof,
    );
    for (target, events) in [(chat_target, mismatch), (messages_target, paused)] {
        let mut exchanges = successful_exchanges();
        exchanges[1] = events;
        let mut provider = ScriptedProvider::new(exchanges);
        let mut errors = ScriptedProvider::new(Vec::new());
        let report = run_provider_probe(
            &target,
            &mut provider,
            &mut errors,
            ProviderProbeEvidenceClass::Fixture,
            7,
        );
        let tool = check(&report.checks, "complete_tool_proposal");
        assert_eq!(tool.status, ProviderProbeCheckStatus::Failed);
        assert_eq!(
            tool.failure_class,
            Some(ProviderProbeFailureClass::UnsupportedCapability)
        );
        assert_not_run(check(&report.checks, "canonical_replay_continuation"));
        assert_not_run(check(&report.checks, "error_classification"));
        assert_eq!(provider.requests.len(), 2);
        assert!(errors.requests.is_empty());
    }
}

#[test]
fn events_from_another_attempt_cannot_prove_usage_or_error_classification() {
    let id = attempt("different-attempt");
    let mut events = classified_error(id.clone());
    events.insert(0, final_usage(&id));
    let mut provider = ScriptedProvider::new(vec![events]);
    let mut errors = ScriptedProvider::new(Vec::new());
    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut errors,
        ProviderProbeEvidenceClass::Fixture,
        8,
    );
    let basic = check(&report.checks, "basic_completion");
    assert_eq!(basic.terminal, None);
    assert_eq!(basic.failure_class, None);
    assert!(!basic.provider_final_usage_observed);
    assert_not_run(check(&report.checks, "provider_usage"));
    assert_not_run(check(&report.checks, "error_classification"));
    assert_eq!(
        check(&report.checks, "terminal_classification").status,
        ProviderProbeCheckStatus::Failed
    );
    assert!(errors.requests.is_empty());
}

#[test]
fn whitespace_or_invalid_task_plan_stops_before_replay() {
    for (index, value) in [
        (0, "  \n\t".to_owned()),
        (
            0,
            "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES + 1),
        ),
        (1, PLAN_ARGUMENTS.replace("null", "123")),
        (1, PLAN_ARGUMENTS.replace(":1,", ":2,")),
        (1, PLAN_ARGUMENTS.replace(":1,", ":null,")),
        (1, PLAN_ARGUMENTS.replacen('{', r#"{"steps":[],"#, 1)),
        (1, format!("{PLAN_ARGUMENTS}{}", " ".repeat(65_536))),
    ] {
        let mut exchanges = successful_exchanges();
        for event in &mut exchanges[index] {
            match event {
                ProviderEvent::AssistantTextDelta { fragment, .. }
                | ProviderEvent::ToolArgumentsDelta { fragment, .. }
                | ProviderEvent::ToolCallFinalized {
                    arguments: fragment,
                    ..
                } => {
                    fragment.clone_from(&value);
                }
                _ => {}
            }
        }
        let mut provider = ScriptedProvider::new(exchanges);
        let mut errors = ScriptedProvider::new(Vec::new());
        let report = run_provider_probe(
            &target(),
            &mut provider,
            &mut errors,
            ProviderProbeEvidenceClass::Fixture,
            9,
        );
        assert_eq!(
            report.checks[index].status,
            ProviderProbeCheckStatus::Failed
        );
        assert_eq!(provider.requests.len(), index + 1);
        assert!(errors.requests.is_empty());
        assert_not_run(check(&report.checks, "canonical_replay_continuation"));
    }
}

#[test]
fn overload_does_not_prove_the_test_credential_was_rejected() {
    let mut provider = ScriptedProvider::new(successful_exchanges());
    let mut reply = classified_error(attempt("provider-probe-error-attempt"));
    let Some(ProviderEvent::Terminal { terminal, .. }) = reply.last_mut() else {
        unreachable!()
    };
    *terminal = ProviderTerminal::failed(
        SafeProviderError::new(ProviderFailureClass::Overload, "http_503", "Unavailable").unwrap(),
    );
    let mut errors = ScriptedProvider::new(vec![reply]);
    let report = run_provider_probe(
        &target(),
        &mut provider,
        &mut errors,
        ProviderProbeEvidenceClass::Fixture,
        9,
    );
    assert_eq!(
        check(&report.checks, "error_classification").status,
        ProviderProbeCheckStatus::Failed
    );
    assert!(!report.passed());
}

#[test]
fn configured_probe_isolates_text_and_accepts_the_advertised_tool_arguments() {
    let output = std::process::Command::new("python3")
        .args(["-I", "-B", "tests/support/provider_probe.py"])
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
