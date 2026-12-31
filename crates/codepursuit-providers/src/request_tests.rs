use crate::openai_parts::encode_continuation as encode_openai_continuation;
use crate::request::sealed::NativeProviderRequestEncoder;
use crate::{
    AnthropicMessagesAdapter, AnthropicPromptCache, AnthropicThinking, ChatCompletionsAdapter,
    ChatCompletionsDialect, GeminiGenerateContentAdapter, NativeProviderAdapter,
    NativeReasoningEffort, NativeTransportEnd, OpenAiResponsesAdapter, ProviderToolDefinition,
};
use base64::Engine as _;
use codepursuit_core::{
    AccountProfileIdentity, AssistantContinuation, AuthorizationDecision, CasBlobReferenceV1,
    CasSensitivity, ContextAttachmentReader, ContextBudgetConsumer, ContextBudgetMode,
    ContextCompiler, EffectExecutor, EffectRecovery, InputAttachment, InputAttachmentPath,
    PlannedEffect, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderEvent, ProviderKind,
    ProviderModelIdentity, ProviderRequest, ProviderServiceTier, ProviderSpeed, ProviderTargetV1,
    ProviderTransportOptionsFingerprint, RuntimeDriver, RuntimeStep, SemanticLedgerEntry,
    SessionState, Sha256Digest, ToolIntent, ToolPrincipal, ToolPrincipalKind, ToolProposal,
    TurnInputSource,
};
use codepursuit_protocol::{
    AssistantItemId, CanonicalToolOutcome, CommandId, ContextEpoch, EffectId, EffectOutcome,
    ModelAttemptId, NotExecutedToolOutcome, TimestampSource, ToolCallId, ToolImageReference,
    ToolNotExecutedReason, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
    WorkspaceId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeEffectExecutor, FakeEffectStep, FakeJournal,
    FakeToolPlanner, RecordingAuthorizer, ScriptedApproval,
};
use serde_json::{Value, json};

fn target(kind: &str, surface: &str) -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new(kind).unwrap(),
        ProviderEndpointV1::new(
            format!("https://{kind}.fixture.invalid"),
            "/v1",
            format!("{kind}-destination-v1"),
        )
        .unwrap(),
        AccountProfileIdentity::profile(format!("{kind}-fixture-profile")).unwrap(),
        ProviderApiSurfaceV1::new(surface, "fixture-v1").unwrap(),
        ProviderModelIdentity::new(format!("{kind}-fixture-model-v1")).unwrap(),
        ProviderTransportOptionsFingerprint::new(format!("{kind}-transport-v1")).unwrap(),
    )
}

fn bound_history(source: ProviderTargetV1, value: AssistantContinuation) -> AssistantContinuation {
    value.with_origin(source.connection_digest(), source.model().clone())
}

fn tool_definition() -> ProviderToolDefinition {
    named_tool_definition("read_file")
}

fn named_tool_definition(name: &str) -> ProviderToolDefinition {
    ProviderToolDefinition::new(
        name,
        "Read one workspace file",
        json!({
            "type":"object",
            "properties":{"path":{"type":"string"}},
            "required":["path"],
        }),
    )
    .unwrap()
}

fn request() -> ProviderRequest {
    request_with_operation("read_file")
}

#[test]
fn model_selection_encodes_native_effort_without_replacing_conversation_or_tools() {
    let mut adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions")
            .with_model(ProviderModelIdentity::new("deepseek-v4-flash").unwrap()),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let before: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    adapter
        .select_model(
            ProviderModelIdentity::new("deepseek-v4-pro").unwrap(),
            Some(crate::NativeReasoningEffort::new("low").unwrap()),
            None,
            None,
        )
        .unwrap();
    let after: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert_eq!(after["model"], "deepseek-v4-pro");
    assert_eq!(after["reasoning_effort"], "low");
    assert_eq!(after["messages"], before["messages"]);
    assert_eq!(after["tools"], before["tools"]);
    assert!(after.get("thinking").is_none());
    adapter
        .select_model(
            ProviderModelIdentity::new("unmapped-model").unwrap(),
            Some(crate::NativeReasoningEffort::new("future-level").unwrap()),
            None,
            None,
        )
        .unwrap();
    let unknown: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert_eq!(unknown["model"], "unmapped-model");
    assert_eq!(unknown["reasoning_effort"], "future-level");
    adapter
        .select_model(
            ProviderModelIdentity::new("deepseek-flash").unwrap(),
            Some(crate::NativeReasoningEffort::new("none").unwrap()),
            None,
            None,
        )
        .unwrap();
    let explicit_none: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert_eq!(explicit_none["reasoning_effort"], "none");
    adapter
        .select_model(
            ProviderModelIdentity::new("deepseek-v4-pro").unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
    let native: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert!(native.get("reasoning_effort").is_none());
}

#[test]
fn openai_responses_encodes_an_unknown_model_and_exact_effort_token() {
    let mut adapter = OpenAiResponsesAdapter::new(
        target("openai", "responses")
            .with_model(ProviderModelIdentity::new("future-openai-model").unwrap()),
    )
    .unwrap();
    adapter
        .select_model(
            ProviderModelIdentity::new("future-openai-model").unwrap(),
            Some(NativeReasoningEffort::new("future-level").unwrap()),
            None,
            None,
        )
        .unwrap();
    let explicit: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert_eq!(explicit["model"], "future-openai-model");
    assert_eq!(explicit["reasoning"]["effort"], "future-level");

    adapter
        .select_model(
            ProviderModelIdentity::new("future-openai-model").unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
    let default: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert!(default.get("reasoning").is_none());
}

// Transport options leave token admission unchanged, but the encoded size
// and the identity used for later input calibration must reflect the new wire.
fn check_option_budget(
    adapter: &dyn NativeProviderAdapter,
    request: &ProviderRequest,
    original: &codepursuit_core::ContextBudgetAssessment,
) {
    let current = adapter
        .context_budget_consumer(None, None)
        .unwrap()
        .assess(crate::request::request_context(request).unwrap())
        .unwrap();
    let info = current.request_estimate().unwrap();
    let previous = original.request_estimate().unwrap();
    assert_eq!(
        info.request_bytes,
        adapter.encode_request(request, None).unwrap().body().len()
    );
    assert_ne!(info.prefix, previous.prefix);
    let mut expected = previous.clone();
    expected.request_bytes = info.request_bytes;
    expected.prefix = info.prefix.clone();
    assert_eq!(current, original.clone().with_request_estimate(expected));
}

#[test]
fn service_tier_openai_requests_preserve_values_and_configuration() {
    let mut adapter = OpenAiResponsesAdapter::new(target("openai", "responses"))
        .unwrap()
        .tools(vec![tool_definition()]);
    let request = request();
    let context = crate::request::request_context(&request).unwrap();
    let original = json_body_for(&adapter, &request);
    assert!(original.get("service_tier").is_none());
    let original_budget = adapter
        .context_budget_consumer(None, None)
        .unwrap()
        .assess(context)
        .unwrap();
    let tiers = [
        "auto",
        "default",
        "flex",
        "scale",
        "priority",
        "fast",
        "ultrafast",
    ];
    for tier in tiers {
        adapter
            .set_service_tier(Some(ProviderServiceTier::new(tier).unwrap()))
            .unwrap();
        let mut body = json_body_for(&adapter, &request);
        assert_eq!(
            body.as_object_mut().unwrap().remove("service_tier"),
            Some(json!(tier))
        );
        assert_eq!(body, original);
        check_option_budget(&adapter, &request, &original_budget);
    }

    let mut cloned = adapter.clone();
    cloned
        .select_model(
            ProviderModelIdentity::new("new-model").unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        json_body_for(&cloned, &request)["service_tier"],
        "ultrafast"
    );
    let error = cloned
        .set_service_tier(Some(ProviderServiceTier::new("future").unwrap()))
        .unwrap_err();
    for tier in tiers {
        assert!(
            error.detail().split([',', ' ']).any(|word| word == tier),
            "{error}"
        );
    }
    assert!(!error.detail().contains("future"));
    assert_eq!(
        json_body_for(&cloned, &request)["service_tier"],
        "ultrafast"
    );
    cloned.set_service_tier(None).unwrap();
    assert!(
        json_body_for(&cloned, &request)
            .get("service_tier")
            .is_none()
    );
}

#[test]
fn service_tier_other_surfaces_reject_nonempty_and_emit_no_field() {
    let mut adapters: Vec<Box<dyn NativeProviderAdapter>> = vec![
        Box::new(OpenAiResponsesAdapter::new(target("deepseek", "responses")).unwrap()),
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
    ];
    for (kind, dialect) in [
        ("deepseek", ChatCompletionsDialect::DeepSeek),
        ("kimi", ChatCompletionsDialect::Kimi),
        ("zai", ChatCompletionsDialect::ZaiGlm),
        ("custom", ChatCompletionsDialect::Custom),
    ] {
        adapters.push(Box::new(
            ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect).unwrap(),
        ));
    }
    for adapter in &mut adapters {
        adapter.set_service_tier(None).unwrap();
        assert!(
            adapter
                .set_service_tier(Some(ProviderServiceTier::new("priority").unwrap()))
                .is_err()
        );
        assert!(json_body(adapter.as_ref()).get("service_tier").is_none());
    }
}

#[test]
fn anthropic_speed_requests_preserve_configuration_and_reject_unknown_values() {
    let mut adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages"))
        .unwrap()
        .tools(vec![tool_definition()]);
    let request = request();
    let context = crate::request::request_context(&request).unwrap();
    let original = json_body_for(&adapter, &request);
    assert!(original.get("speed").is_none());
    let original_budget = adapter
        .context_budget_consumer(None, None)
        .unwrap()
        .assess(context)
        .unwrap();
    for speed in ["standard", "fast"] {
        adapter
            .set_anthropic_speed(Some(ProviderSpeed::new(speed).unwrap()))
            .unwrap();
        let mut body = json_body_for(&adapter, &request);
        assert_eq!(
            body.as_object_mut().unwrap().remove("speed"),
            Some(json!(speed))
        );
        assert_eq!(body, original);
        check_option_budget(&adapter, &request, &original_budget);
    }

    let mut cloned = adapter.clone();
    cloned
        .select_model(
            ProviderModelIdentity::new("new-anthropic-model").unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(json_body_for(&cloned, &request)["speed"], "fast");
    assert!(
        cloned
            .set_anthropic_speed(Some(ProviderSpeed::new("future").unwrap()))
            .is_err()
    );
    assert_eq!(json_body_for(&cloned, &request)["speed"], "fast");
    cloned.set_anthropic_speed(None).unwrap();
    assert!(json_body_for(&cloned, &request).get("speed").is_none());
    assert_eq!(json_body_for(&adapter, &request)["speed"], "fast");
}

#[test]
fn anthropic_speed_other_surfaces_reject_nonempty_settings() {
    let mut adapters: Vec<Box<dyn NativeProviderAdapter>> = vec![
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
        Box::new(
            ChatCompletionsAdapter::new(
                target("custom", "chat_completions"),
                ChatCompletionsDialect::Custom,
            )
            .unwrap(),
        ),
    ];
    for adapter in &mut adapters {
        adapter.set_anthropic_speed(None).unwrap();
        assert!(
            adapter
                .set_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap()))
                .is_err()
        );
        assert!(json_body(adapter.as_ref()).get("speed").is_none());
    }
}

#[test]
fn native_effort_reaches_anthropic_kimi_and_zai_and_defaults_to_omission() {
    let effort = NativeReasoningEffort::new("future-level").unwrap();

    let mut anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let default = json_body(&anthropic);
    assert!(default.get("output_config").is_none());
    anthropic
        .select_model(
            ProviderModelIdentity::new("future-anthropic-model").unwrap(),
            Some(effort.clone()),
            Some(AnthropicThinking::Adaptive),
            None,
        )
        .unwrap();
    let explicit = json_body(&anthropic);
    assert_eq!(explicit["output_config"]["effort"], "future-level");
    assert_eq!(explicit["thinking"]["type"], "adaptive");

    for (kind, dialect) in [
        ("kimi", ChatCompletionsDialect::Kimi),
        ("zai", ChatCompletionsDialect::ZaiGlm),
    ] {
        let mut adapter =
            ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect).unwrap();
        let default = json_body(&adapter);
        assert!(default.get("reasoning_effort").is_none(), "{kind}");
        adapter
            .select_model(
                ProviderModelIdentity::new(format!("future-{kind}-model")).unwrap(),
                Some(effort.clone()),
                None,
                None,
            )
            .unwrap();
        let explicit = json_body(&adapter);
        assert_eq!(explicit["reasoning_effort"], "future-level", "{kind}");
    }
}

#[test]
fn native_effort_surface_support_stays_bounded_to_real_consumers() {
    for (kind, surface) in [
        ("openai", "responses"),
        ("deepseek", "chat_completions"),
        ("deepseek", "responses"),
        ("anthropic", "messages"),
        ("kimi", "chat_completions"),
        ("zai", "chat_completions"),
    ] {
        assert!(
            NativeReasoningEffort::is_supported_surface(&target(kind, surface)),
            "{kind}/{surface}"
        );
    }
    assert!(!NativeReasoningEffort::is_supported_surface(&target(
        "gemini",
        "generate_content"
    )));
    assert!(!NativeReasoningEffort::is_supported_surface(&target(
        "custom",
        "chat_completions"
    )));
    assert_eq!(
        NativeReasoningEffort::known_levels_for(
            &target("deepseek", "responses")
                .with_model(ProviderModelIdentity::new("deepseek-flash").unwrap())
        ),
        ["none", "low", "high", "max"]
    );
    assert!(NativeReasoningEffort::known_levels_for(&target("deepseek", "responses")).is_empty());
}

#[test]
fn deepseek_history_preserves_private_reasoning_and_distinct_assistant_messages() {
    let history = |kind| {
        let turn_id = TurnId::new("thinking-turn").unwrap();
        let call_id = ToolCallId::new("thinking-call").unwrap();
        let mut ledger = vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "read the source".to_owned(),
            attachments: Vec::new(),
        }];
        for (id, text, reasoning) in [
            ("old", "earlier non-thinking reply", None),
            (
                "progress",
                "Checking the source.",
                Some("private-analysis-one"),
            ),
            ("tool", "", Some("private-analysis-two")),
        ] {
            ledger.push(SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn_id.clone(),
                attempt_id: ModelAttemptId::new(id).unwrap(),
                assistant_item_id: AssistantItemId::new(id).unwrap(),
                text: text.to_owned(),
                continuation: reasoning.map(|value| {
                    bound_history(
                        target(kind, "chat_completions"),
                        AssistantContinuation::new(value.to_owned()),
                    )
                }),
            });
        }
        ledger.push(SemanticLedgerEntry::ToolProposalRejected {
            turn_id,
            attempt_id: ModelAttemptId::new("tool").unwrap(),
            tool_call_id: call_id.clone(),
            proposal: ToolProposal::new(call_id, "read_file", r#"{"path":"missing.rs"}"#).unwrap(),
            message: "file not found".to_owned(),
        });
        ProviderRequest::Continue {
            attempt_id: ModelAttemptId::new("next").unwrap(),
            context: ContextCompiler::default()
                .compile(ContextEpoch(0), &ledger)
                .unwrap(),
        }
    };
    let unbound = AssistantContinuation::new("private-analysis".to_owned());
    let error = crate::permits_native_replay(&target("deepseek", "chat_completions"), &unbound)
        .unwrap_err();
    assert!(error.detail().contains("no source binding"));
    assert!(!error.detail().contains(unbound.as_str()));
    let request = history("deepseek");
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let encoded = adapter.encode_request(&request, None).unwrap();
    let body: Value = serde_json::from_slice(encoded.body()).unwrap();
    let assistants = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(assistants.len(), 3);
    assert_eq!(assistants[0]["reasoning_content"], "");
    assert_eq!(assistants[1]["content"], "Checking the source.");
    assert_eq!(assistants[1]["reasoning_content"], "private-analysis-one");
    assert!(assistants[1].get("tool_calls").is_none());
    assert_eq!(assistants[2]["content"], "");
    assert_eq!(assistants[2]["reasoning_content"], "private-analysis-two");
    assert_eq!(assistants[2]["tool_calls"][0]["id"], "thinking-call");
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    assert!(!format!("{request:?}").contains("private-analysis"));
    let custom = ChatCompletionsAdapter::new(
        target("custom", "chat_completions"),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();
    let error = custom.encode_request(&request, None).unwrap_err();
    assert!(error.detail().contains("another Provider connection"));
    assert!(!error.detail().contains("private-analysis"));
    let other_model = ProviderModelIdentity::new("another-model").unwrap();
    let deepseek = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions").with_model(other_model.clone()),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    assert_eq!(
        json_body_for(&deepseek, &request)["messages"],
        body["messages"]
    );
    let request = history("custom");
    let custom_body = json_body_for(&custom, &request);
    let other_custom = ChatCompletionsAdapter::new(
        target("custom", "chat_completions").with_model(other_model),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();
    let public = json_body_for(&other_custom, &request);
    assert!(!public.to_string().contains("private-analysis"));
    assert_eq!(public["messages"][2]["content"], "Checking the source.");
    assert_eq!(
        public["messages"][3]["tool_calls"][0]["id"],
        "thinking-call"
    );
    assert_eq!(public["messages"][4]["tool_call_id"], "thinking-call");
    let custom_assistants = custom_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(custom_assistants.len(), 3);
    assert!(custom_assistants[0].get("reasoning").is_none());
    assert!(custom_assistants[0].get("reasoning_content").is_none());
    assert_eq!(custom_assistants[1]["reasoning"], "private-analysis-one");
    assert!(custom_assistants[1].get("reasoning_content").is_none());
    assert_eq!(custom_assistants[2]["reasoning"], "private-analysis-two");
    assert_eq!(custom_assistants[2]["tool_calls"][0]["id"], "thinking-call");
    assert!(custom_assistants[2].get("reasoning_content").is_none());
    assert!(!format!("{custom_body}").contains("reasoning_content"));
}

#[test]
fn chat_replays_tool_only_interleaved_batch_from_its_first_call() {
    let turn_id = TurnId::new("tool-only-turn").unwrap();
    let attempt_id = ModelAttemptId::new("tool-only-attempt").unwrap();
    let call_a = ToolCallId::new("tool-only-call-a").unwrap();
    let call_b = ToolCallId::new("tool-only-call-b").unwrap();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "inspect two files".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: call_a.clone(),
            proposal: ToolProposal::new(call_a, "read_file", r#"{"path":"A.txt"}"#).unwrap(),
            message: "approval denied A".to_owned(),
        },
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id,
            attempt_id,
            tool_call_id: call_b.clone(),
            proposal: ToolProposal::new(call_b, "read_file", r#"{"path":"B.txt"}"#).unwrap(),
            message: "approval denied B".to_owned(),
        },
    ];
    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let request = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("tool-only-next").unwrap(),
        context,
    };
    let adapter = ChatCompletionsAdapter::new(
        target("zai", "chat_completions"),
        ChatCompletionsDialect::ZaiGlm,
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let body = json_body_for(&adapter, &request);
    let messages = body["messages"].as_array().unwrap();
    let assistants = messages
        .iter()
        .filter(|message| message["role"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(assistants.len(), 1);
    assert_eq!(assistants[0]["content"], "");
    assert_eq!(assistants[0]["reasoning_content"], "");
    assert_eq!(assistants[0]["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(
        messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .count(),
        2
    );
}

#[test]
fn chat_replays_reused_tool_call_id_when_attempt_identity_changes() {
    let turn_id = TurnId::new("reused-call-turn").unwrap();
    let attempt_a = ModelAttemptId::new("reused-call-attempt-a").unwrap();
    let attempt_b = ModelAttemptId::new("reused-call-attempt-b").unwrap();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "retry the same operation".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_a.clone(),
            assistant_item_id: AssistantItemId::new("reused-call-assistant-a").unwrap(),
            text: "I will try the operation.".to_owned(),
            continuation: Some(bound_history(
                target("kimi", "chat_completions"),
                AssistantContinuation::new("private-reasoning-a".to_owned()),
            )),
        },
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id: turn_id.clone(),
            attempt_id: attempt_a,
            tool_call_id: ToolCallId::new("reused-call").unwrap(),
            proposal: ToolProposal::new(
                ToolCallId::new("reused-call").unwrap(),
                "read_file",
                r#"{"path":"first.txt"}"#,
            )
            .unwrap(),
            message: "first attempt rejected".to_owned(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_b.clone(),
            assistant_item_id: AssistantItemId::new("reused-call-assistant-b").unwrap(),
            text: "I will retry the operation.".to_owned(),
            continuation: Some(bound_history(
                target("kimi", "chat_completions"),
                AssistantContinuation::new("private-reasoning-b".to_owned()),
            )),
        },
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id,
            attempt_id: attempt_b,
            tool_call_id: ToolCallId::new("reused-call").unwrap(),
            proposal: ToolProposal::new(
                ToolCallId::new("reused-call").unwrap(),
                "read_file",
                r#"{"path":"second.txt"}"#,
            )
            .unwrap(),
            message: "second attempt rejected".to_owned(),
        },
    ];
    let request = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("reused-call-next").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(0), &ledger)
            .unwrap(),
    };
    let adapter = ChatCompletionsAdapter::new(
        target("kimi", "chat_completions"),
        ChatCompletionsDialect::Kimi,
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let messages = json_body_for(&adapter, &request)["messages"]
        .as_array()
        .unwrap()
        .clone();
    let assistants = messages
        .iter()
        .filter(|message| message["role"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(assistants.len(), 2);
    assert_eq!(assistants[0]["reasoning_content"], "private-reasoning-a");
    assert_eq!(assistants[1]["reasoning_content"], "private-reasoning-b");
    assert_eq!(assistants[0]["tool_calls"][0]["id"], "reused-call");
    assert_eq!(assistants[1]["tool_calls"][0]["id"], "reused-call");
    let outcomes = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes[0]["content"]
            .as_str()
            .unwrap()
            .contains("first attempt")
    );
    assert!(
        outcomes[1]["content"]
            .as_str()
            .unwrap()
            .contains("second attempt")
    );
}

#[test]
fn chat_wire_replays_the_context_generated_by_runtime_as_one_multi_call_assistant() {
    for (kind, dialect) in [
        ("kimi", ChatCompletionsDialect::Kimi),
        ("zai", ChatCompletionsDialect::ZaiGlm),
    ] {
        const PRIVATE_REASONING: &str = "runtime-private-reasoning";
        let adapter = ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect)
            .unwrap()
            .tools(vec![tool_definition()]);
        let response = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({
                "id":"runtime-multi-call",
                "model":format!("{kind}-fixture-model-v1"),
                "choices":[{"index":0,"delta":{
                    "role":"assistant",
                    "reasoning_content":"",
                    "tool_calls":[{"index":0,"id":"runtime-call-a","type":"function",
                        "function":{"name":"read_file","arguments":r#"{"path":"A.txt"}"#}}]
                },"finish_reason":null}]
            }),
            json!({
                "id":"runtime-multi-call",
                "model":format!("{kind}-fixture-model-v1"),
                "choices":[{"index":0,"delta":{
                    "reasoning_content":PRIVATE_REASONING,
                    "tool_calls":[{"index":1,"id":"runtime-call-b","type":"function",
                        "function":{"name":"read_file","arguments":r#"{"path":"A.txt"}"#}}]
                },"finish_reason":null}]
            }),
            json!({
                "id":"runtime-multi-call",
                "model":format!("{kind}-fixture-model-v1"),
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}
            }),
        );
        let mut journal = FakeJournal::new(
            SessionState::new(
                codepursuit_protocol::SessionId::new("runtime-wire-session").unwrap(),
            ),
            DeterministicClock::new(
                1_000,
                1,
                TimestampSource::new("runtime-wire-clock").unwrap(),
            )
            .unwrap(),
            DeterministicIds::new("runtime-wire-journal").unwrap(),
        );
        let mut ids = DeterministicIds::new("runtime-wire").unwrap();
        let mut driver = RuntimeDriver::default();
        let mut planner = FakeToolPlanner::single(
            "read_file",
            "{\"path\":\"A.txt\"}",
            Vec::new(),
            Vec::new(),
            EffectId::new("runtime-wire-effect").unwrap(),
            EffectRecovery::ManualRecovery,
        );
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
        let mut approval = ScriptedApproval::new(codepursuit_protocol::ApprovalDecision::Deny);
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request: _,
        } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("runtime-wire-turn").unwrap(),
                "inspect both files",
            )
            .unwrap()
        else {
            panic!("the runtime must dispatch the initial request")
        };
        let events = adapter.normalize(
            &attempt_id,
            &[response.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        let RuntimeStep::ProviderDispatch {
            request: ProviderRequest::Continue { context, .. },
            ..
        } = driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Ok(events),
            )
            .unwrap()
        else {
            panic!("denied tool proposals must still produce the next continuation request")
        };

        let assistant = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                codepursuit_core::ContextFragmentContent::AssistantMessage {
                    continuation: Some(continuation),
                    ..
                } => Some(continuation.as_str()),
                _ => None,
            })
            .expect("runtime context must retain the accepted native continuation");
        assert_eq!(assistant, PRIVATE_REASONING);
        let calls = context
            .fragments()
            .iter()
            .filter_map(|fragment| match fragment.content() {
                codepursuit_core::ContextFragmentContent::ToolCall { tool_call_id, .. } => {
                    Some(tool_call_id.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(calls, ["runtime-call-a", "runtime-call-b"]);

        let body: Value = serde_json::from_slice(
            adapter
                .encode_request(
                    &ProviderRequest::Continue {
                        attempt_id: ModelAttemptId::new("runtime-wire-next").unwrap(),
                        context,
                    },
                    None,
                )
                .unwrap()
                .body(),
        )
        .unwrap();
        let messages = body["messages"].as_array().unwrap();
        let assistants = messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .collect::<Vec<_>>();
        assert_eq!(assistants.len(), 1);
        assert_eq!(assistants[0]["reasoning_content"], PRIVATE_REASONING);
        assert_eq!(assistants[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(assistants[0]["tool_calls"][0]["id"], "runtime-call-a");
        assert_eq!(assistants[0]["tool_calls"][1]["id"], "runtime-call-b");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .count(),
            2
        );
    }
}

#[test]
fn anthropic_prompt_cache_is_opt_in_and_survives_model_selection() {
    let target = target("anthropic", "messages");
    let tools = vec![tool_definition()];
    let request = request_with_agent_instruction();
    let context = crate::request::request_context(&request).unwrap();
    let adapter = AnthropicMessagesAdapter::new(target.clone())
        .unwrap()
        .tools(tools.clone());
    let default = adapter.encode_request(&request, None).unwrap();
    let default_bytes = default.body();
    let original_value = crate::request::anthropic_messages_value(
        &target,
        &tools,
        context,
        None,
        None,
        None,
        Some(crate::request::CODING_OUTPUT_TOKENS),
    )
    .unwrap();
    let original_bytes = serde_json::to_vec(&original_value).unwrap();
    assert_eq!(default_bytes, original_bytes.as_slice());
    assert!(original_value.get("cache_control").is_none());
    assert!(!original_value["system"].as_array().unwrap().is_empty());
    assert!(!original_value["messages"].as_array().unwrap().is_empty());
    assert_eq!(original_value["tools"].as_array().unwrap().len(), 1);
    let default_budget = adapter
        .context_budget_consumer(None, None)
        .unwrap()
        .assess(context)
        .unwrap();

    for (cache, ttl) in [
        (AnthropicPromptCache::FiveMinutes, "5m"),
        (AnthropicPromptCache::OneHour, "1h"),
    ] {
        assert_eq!(cache.as_str(), ttl);
        let configured = adapter.clone().prompt_cache(Some(cache));
        let mut cached_value = json_body_for(&configured, &request);
        assert_eq!(
            cached_value
                .as_object_mut()
                .unwrap()
                .remove("cache_control"),
            Some(json!({"type":"ephemeral", "ttl":ttl}))
        );
        assert_eq!(cached_value, original_value);
        check_option_budget(&configured, &request, &default_budget);
        let disabled = configured.prompt_cache(None);
        let disabled_request = disabled.encode_request(&request, None).unwrap();
        assert_eq!(disabled_request.body(), default_bytes);
    }

    let mut selected = adapter.prompt_cache(Some(AnthropicPromptCache::OneHour));
    selected
        .select_model(
            ProviderModelIdentity::new("selected-anthropic-model").unwrap(),
            Some(NativeReasoningEffort::new("high").unwrap()),
            Some(AnthropicThinking::Adaptive),
            None,
        )
        .unwrap();
    let mut expected = original_value;
    expected["model"] = json!("selected-anthropic-model");
    expected["output_config"] = json!({"effort":"high"});
    expected["thinking"] =
        json!({"type":"adaptive", "block_binding":{"prefix_mismatch_behavior":"drop_block"}});
    expected["cache_control"] = json!({"type":"ephemeral", "ttl":"1h"});
    assert_eq!(json_body_for(&selected, &request), expected);
}

#[test]
fn anthropic_wire_replays_native_thinking_and_interleaved_tool_round_from_runtime() {
    const GUIDANCE: &str = "Compare both files before answering.";
    const OUTPUT_A: &str = "PUBLIC-ANTHROPIC-A";
    const OUTPUT_B: &str = "PUBLIC-ANTHROPIC-B";

    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages"))
        .unwrap()
        .tools(vec![tool_definition()])
        .prompt_cache(Some(AnthropicPromptCache::FiveMinutes));
    let frames = vec![
        json!({
            "type":"message_start",
            "message":{"id":"native-round","type":"message","role":"assistant",
                "content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,
                "stop_sequence":null,"usage":{"input_tokens":11,
                "cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":0}}
        }),
        json!({"type":"content_block_start","index":4,
            "content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":4,
            "delta":{"type":"thinking_delta","thinking":""}}),
        json!({"type":"content_block_delta","index":4,
            "delta":{"type":"thinking_delta","thinking":"private"}}),
        json!({"type":"content_block_delta","index":4,
            "delta":{"type":"signature_delta","signature":"signed"}}),
        json!({"type":"content_block_stop","index":4}),
        json!({"type":"content_block_start","index":7,
            "content_block":{"type":"redacted_thinking","data":"redacted-by-service"}}),
        json!({"type":"content_block_stop","index":7}),
        json!({"type":"content_block_start","index":9,
            "content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":9,
            "delta":{"type":"text_delta","text":"I will inspect both files."}}),
        json!({"type":"content_block_stop","index":9}),
        json!({"type":"content_block_start","index":11,
            "content_block":{"type":"tool_use","id":"native-call-a","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":11,
            "delta":{"type":"input_json_delta","partial_json":"{\"path\":\"A.txt\"}"}}),
        json!({"type":"content_block_stop","index":11}),
        json!({"type":"content_block_start","index":12,
            "content_block":{"type":"tool_use","id":"native-call-b","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":12,
            "delta":{"type":"input_json_delta","partial_json":"{\"path\":\"A.txt\"}"}}),
        json!({"type":"content_block_stop","index":12}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"input_tokens":17,"cache_creation_input_tokens":2,
                "cache_read_input_tokens":4,"output_tokens":8}}),
        json!({"type":"message_stop"}),
    ];
    let response = frames
        .into_iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {}\n\n",
                frame["type"].as_str().unwrap(),
                frame
            )
        })
        .collect::<String>();
    let mut journal = FakeJournal::new(
        SessionState::new(
            codepursuit_protocol::SessionId::new("anthropic-native-session").unwrap(),
        ),
        DeterministicClock::new(
            1_000,
            1,
            TimestampSource::new("anthropic-native-clock").unwrap(),
        )
        .unwrap(),
        DeterministicIds::new("anthropic-native-journal").unwrap(),
    );
    let mut ids = DeterministicIds::new("anthropic-native").unwrap();
    let mut driver = RuntimeDriver::default();
    let turn_id = TurnId::new("anthropic-native-turn").unwrap();
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"A.txt\"}",
        Vec::new(),
        Vec::new(),
        EffectId::new("anthropic-native-effect").unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(codepursuit_protocol::ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, OUTPUT_A),
        FakeEffectStep::returned(EffectOutcome::Applied, OUTPUT_B),
    ]);
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            turn_id.clone(),
            "inspect both files",
        )
        .unwrap()
    else {
        panic!("the runtime must dispatch the initial request")
    };
    let events = adapter.normalize(
        &attempt_id,
        &[response.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    let usage = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        })
        .expect("Anthropic final usage must be observed");
    assert_eq!(usage.input_tokens(), Some(23));
    assert_eq!(usage.cached_input_tokens(), Some(4));
    assert_eq!(usage.cache_creation_input_tokens(), Some(2));
    assert_eq!(usage.output_tokens(), Some(8));
    assert_eq!(usage.total_tokens(), Some(31));
    driver
        .admit_turn_guidance(
            &journal,
            CommandId::new("anthropic-guidance-command").unwrap(),
            turn_id.clone(),
            GUIDANCE.to_owned(),
        )
        .expect("guidance is accepted before the settled tool round is promoted");
    let tool_attempt_id = attempt_id.clone();
    let RuntimeStep::EffectDispatch(first_dispatch) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            attempt_id,
            Ok(events),
        )
        .unwrap()
    else {
        panic!("the first native Tool call must reach its effect")
    };
    let first_request = first_dispatch.request();
    let first_tool_call_id = first_request.intent().tool_call_id().clone();
    let first_intent_digest = first_request.intent().digest().clone();
    let first_effect_id = first_request.effect().effect_id().clone();
    let first_completion = executor.execute(*first_dispatch).unwrap();
    let RuntimeStep::EffectDispatch(second_dispatch) = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            tool_attempt_id.clone(),
            first_tool_call_id,
            first_intent_digest,
            first_effect_id,
            Ok(first_completion),
            Ok(None),
        )
        .unwrap()
    else {
        panic!("the second native Tool call must follow the first effect")
    };
    let second_request = second_dispatch.request();
    let second_tool_call_id = second_request.intent().tool_call_id().clone();
    let second_intent_digest = second_request.intent().digest().clone();
    let second_effect_id = second_request.effect().effect_id().clone();
    let second_completion = executor.execute(*second_dispatch).unwrap();
    let RuntimeStep::ProviderDispatch {
        request: ProviderRequest::Continue { context, .. },
        ..
    } = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            tool_attempt_id,
            second_tool_call_id,
            second_intent_digest,
            second_effect_id,
            Ok(second_completion),
            Ok(None),
        )
        .unwrap()
    else {
        panic!("both settled native Tool effects must promote guidance")
    };
    let continuation = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("anthropic-native-next").unwrap(),
        context,
    };
    let body = json_body_for(&adapter.clone().prompt_cache(None), &continuation);
    for (cache, ttl) in [
        (AnthropicPromptCache::FiveMinutes, "5m"),
        (AnthropicPromptCache::OneHour, "1h"),
    ] {
        let cached = adapter.clone().prompt_cache(Some(cache));
        let mut cached_body = json_body_for(&cached, &continuation);
        assert_eq!(
            cached_body.as_object_mut().unwrap().remove("cache_control"),
            Some(json!({"type":"ephemeral", "ttl":ttl}))
        );
        assert_eq!(cached_body, body);
    }
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "inspect both files");
    assert!(messages.iter().all(|message| {
        message["content"]
            .as_array()
            .is_some_and(|content| !content.is_empty())
    }));
    let assistants = messages
        .iter()
        .filter(|message| message["role"] == "assistant")
        .collect::<Vec<_>>();
    assert_eq!(assistants.len(), 1);
    assert_eq!(assistants[0]["content"][0]["type"], "thinking");
    assert_eq!(assistants[0]["content"][0]["thinking"], "private");
    assert_eq!(assistants[0]["content"][0]["signature"], "signed");
    assert_eq!(assistants[0]["content"][1]["type"], "redacted_thinking");
    assert_eq!(assistants[0]["content"][2]["type"], "text");
    assert_eq!(
        assistants[0]["content"][2]["text"],
        "I will inspect both files."
    );
    assert_eq!(assistants[0]["content"][3]["type"], "tool_use");
    assert_eq!(assistants[0]["content"][3]["id"], "native-call-a");
    assert_eq!(assistants[0]["content"][3]["name"], "read_file");
    assert_eq!(assistants[0]["content"][4]["type"], "tool_use");
    assert_eq!(assistants[0]["content"][4]["id"], "native-call-b");
    assert_eq!(assistants[0]["content"][4]["name"], "read_file");
    let tool_results = messages[2]["content"].as_array().unwrap();
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(tool_results.len(), 2);
    assert_eq!(tool_results[0]["type"], "tool_result");
    assert_eq!(tool_results[0]["tool_use_id"], "native-call-a");
    assert_eq!(tool_results[1]["type"], "tool_result");
    assert_eq!(tool_results[1]["tool_use_id"], "native-call-b");
    let result_a: Value =
        serde_json::from_str(tool_results[0]["content"].as_str().unwrap()).unwrap();
    let result_b: Value =
        serde_json::from_str(tool_results[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result_a["payload"]["result"]["content"]["value"], OUTPUT_A);
    assert_eq!(result_b["payload"]["result"]["content"]["value"], OUTPUT_B);
    assert_eq!(messages[3]["role"], "user");
    assert_eq!(messages[3]["content"][0]["type"], "text");
    assert_eq!(messages[3]["content"][0]["text"], GUIDANCE);
}

#[test]
fn anthropic_thinking_selection_is_explicit_and_validated_at_request_boundary() {
    let mut adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let default: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert!(default.get("thinking").is_none());

    adapter
        .select_model(
            ProviderModelIdentity::new("anthropic-fixture-model-v1").unwrap(),
            None,
            Some(AnthropicThinking::Adaptive),
            None,
        )
        .unwrap();
    let adaptive: Value =
        serde_json::from_slice(adapter.encode_request(&request(), None).unwrap().body()).unwrap();
    assert_eq!(adaptive["thinking"]["type"], "adaptive");
    assert_eq!(
        adaptive["thinking"]["block_binding"]["prefix_mismatch_behavior"],
        "drop_block"
    );

    adapter
        .select_model(
            ProviderModelIdentity::new("anthropic-fixture-model-v1").unwrap(),
            None,
            Some(AnthropicThinking::Enabled {
                budget_tokens: 2_048,
            }),
            None,
        )
        .unwrap();
    let enabled: Value = serde_json::from_slice(
        adapter
            .encode_request(&request(), std::num::NonZeroU32::new(4_096))
            .unwrap()
            .body(),
    )
    .unwrap();
    assert_eq!(enabled["thinking"]["type"], "enabled");
    assert_eq!(enabled["thinking"]["budget_tokens"], 2_048);
    adapter
        .select_model(
            ProviderModelIdentity::new("anthropic-fixture-model-v1").unwrap(),
            None,
            Some(AnthropicThinking::Enabled {
                budget_tokens: 32_000,
            }),
            None,
        )
        .unwrap();
    assert!(adapter.encode_request(&request(), None).is_err());

    adapter
        .select_model(
            ProviderModelIdentity::new("anthropic-fixture-model-v1").unwrap(),
            None,
            Some(AnthropicThinking::Enabled {
                budget_tokens: 40_000,
            }),
            None,
        )
        .unwrap();
    let expanded: Value = serde_json::from_slice(
        adapter
            .encode_request(&request(), std::num::NonZeroU32::new(50_000))
            .unwrap()
            .body(),
    )
    .unwrap();
    assert_eq!(expanded["thinking"]["budget_tokens"], 40_000);
}

#[test]
fn anthropic_input_transformations_are_bounded_optional_diagnostics() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let frames = [
        json!({
            "type":"message_start",
            "message":{"id":"transform-message","type":"message","role":"assistant",
                "content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,
                "stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0},
                "input_transformations":[
                    {"type":"thinking_dropped","reason":"prefix_binding_mismatch","path":"system"},
                    {"type":"thinking_dropped","reason":"future_reason","path":"system"}
                ]}
        }),
        json!({
            "type":"message_delta",
            "delta":{"stop_reason":"end_turn","input_transformations":[
                {"type":"thinking_dropped","reason":"model_binding_mismatch","path":"tools"}
            ]},
            "usage":{"output_tokens":1}
        }),
        json!({"type":"message_stop"}),
    ];
    let response = frames
        .into_iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {}\n\n",
                frame["type"].as_str().unwrap(),
                frame
            )
        })
        .collect::<String>();
    let events = adapter.normalize(
        &ModelAttemptId::new("transform-attempt").unwrap(),
        &[response.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    let diagnostics = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::DiagnosticObserved { diagnostic, .. } => Some(diagnostic),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(diagnostics.len(), 2);
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.event_type() == "anthropic.input_transformations.prefix_binding_mismatch"
    }));
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.event_type() == "anthropic.input_transformations.model_binding_mismatch"
    }));
    assert!(diagnostics.iter().all(|diagnostic| diagnostic.disposition()
        == codepursuit_core::ProviderDiagnosticDisposition::Informational));
}

#[test]
fn anthropic_malformed_output_usage_cannot_publish_an_accepted_response() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let frames = [
        json!({
            "type":"message_start",
            "message":{"id":"bad-usage-message","type":"message","role":"assistant",
                "content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,
                "stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}
        }),
        json!({
            "type":"message_delta",
            "delta":{"stop_reason":"end_turn"},
            "usage":{"output_tokens":"not-a-counter"}
        }),
        json!({"type":"message_stop"}),
    ];
    let response = frames
        .into_iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {}\n\n",
                frame["type"].as_str().unwrap(),
                frame
            )
        })
        .collect::<String>();
    let events = adapter.normalize(
        &ModelAttemptId::new("bad-usage-attempt").unwrap(),
        &[response.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
}

#[test]
fn anthropic_missing_thinking_signature_cannot_publish_a_carrier() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let frames = [
        json!({
            "type":"message_start",
            "message":{"id":"bad-thinking-message","type":"message","role":"assistant",
                "content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,
                "stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}
        }),
        json!({"type":"content_block_start","index":0,
            "content_block":{"type":"thinking","thinking":"private","signature":""}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    let response = frames
        .into_iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {}\n\n",
                frame["type"].as_str().unwrap(),
                frame
            )
        })
        .collect::<String>();
    let events = adapter.normalize(
        &ModelAttemptId::new("bad-thinking-attempt").unwrap(),
        &[response.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
    );
}

#[test]
fn non_openai_adapters_omit_empty_assistant_messages_without_carriers() {
    let turn_id = TurnId::new("empty-message-turn").unwrap();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "keep the empty reply private".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id,
            attempt_id: ModelAttemptId::new("empty-message-attempt").unwrap(),
            assistant_item_id: AssistantItemId::new("empty-message-item").unwrap(),
            text: String::new(),
            continuation: None,
        },
    ];
    let request = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("empty-message-next").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(0), &ledger)
            .unwrap(),
    };

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let anthropic_body = json_body_for(&anthropic, &request);
    assert!(
        !anthropic_body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "assistant")
    );

    let gemini = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let gemini_body = json_body_for(&gemini, &request);
    assert!(
        !gemini_body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|content| content["role"] == "model")
    );

    let chat = ChatCompletionsAdapter::new(
        target("kimi", "chat_completions"),
        ChatCompletionsDialect::Kimi,
    )
    .unwrap();
    let chat_body = json_body_for(&chat, &request);
    assert!(
        !chat_body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "assistant")
    );
}

fn request_with_operation(operation: &str) -> ProviderRequest {
    request_with_operation_and_compiler(operation, ContextCompiler::default())
}

fn request_with_agent_instruction() -> ProviderRequest {
    request_with_operation_and_compiler(
        "read_file",
        ContextCompiler::new(
            vec![
                codepursuit_core::ContextInstruction::new_personal(
                    "AGENTS.md",
                    1_000,
                    codepursuit_core::ContextSensitivity::Workspace,
                    "personal coding preference",
                )
                .unwrap(),
            ],
            codepursuit_core::ContextBudget::new(64 * 1024).unwrap(),
        )
        .with_agent_instruction("base agent contract")
        .unwrap(),
    )
}

fn request_with_operation_and_compiler(
    operation: &str,
    compiler: ContextCompiler,
) -> ProviderRequest {
    let turn_id = TurnId::new("turn-context").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-context").unwrap();
    let tool_call_id = ToolCallId::new("call-context").unwrap();
    let second_tool_call_id = ToolCallId::new("call-context-2").unwrap();
    let principal = || {
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "provider-contract",
            WorkspaceId::new("workspace-context").unwrap(),
        )
        .unwrap()
    };
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        principal(),
        operation,
        r#"{"path":"notes.txt"}"#,
        vec!["notes.txt".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("effect-context").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let second_intent = ToolIntent::new(
        second_tool_call_id.clone(),
        principal(),
        operation,
        r#"{"path":"more.txt"}"#,
        vec!["more.txt".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("effect-context-2").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "first user message".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            assistant_item_id: AssistantItemId::new("assistant-context").unwrap(),
            text: "visible assistant reply".to_owned(),
            continuation: None,
        },
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal: ToolProposal::new(tool_call_id.clone(), operation, r#"{"path":"notes.txt"}"#)
                .unwrap(),
            intent,
        },
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: second_tool_call_id.clone(),
            proposal: ToolProposal::new(
                second_tool_call_id.clone(),
                operation,
                r#"{"path":"more.txt"}"#,
            )
            .unwrap(),
            intent: second_intent,
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-context").unwrap(),
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::AuthorizationDenied,
            }),
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id: attempt_id.clone(),
            tool_call_id: second_tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-context-2").unwrap(),
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::AuthorizationDenied,
            }),
        },
    ];
    ProviderRequest::Start {
        attempt_id,
        context: compiler.compile(ContextEpoch(2), &ledger).unwrap(),
    }
}

fn compaction_summary_request(
    budget_consumer: std::sync::Arc<dyn ContextBudgetConsumer>,
) -> ProviderRequest {
    let compiler = ContextCompiler::default().with_budget_consumer(budget_consumer);
    let mut driver = RuntimeDriver::with_context_compiler(compiler);
    let mut journal = FakeJournal::new(
        SessionState::new(codepursuit_protocol::SessionId::new("summary-tool-history").unwrap()),
        DeterministicClock::new(
            1_000,
            1,
            TimestampSource::new("summary-tool-history-clock").unwrap(),
        )
        .unwrap(),
        DeterministicIds::new("summary-tool-history-journal").unwrap(),
    );
    let mut ids = DeterministicIds::new("summary-tool-history-runtime").unwrap();
    let mut planner = FakeToolPlanner::single(
        "read_file",
        r#"{"path":"notes.txt"}"#,
        Vec::new(),
        Vec::new(),
        EffectId::new("summary-history-effect").unwrap(),
        EffectRecovery::SafeRetry,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(codepursuit_protocol::ApprovalDecision::Deny);

    let first_attempt = match driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("summary-history-tool-turn").unwrap(),
            "Read the notes file.",
        )
        .unwrap()
    {
        RuntimeStep::ProviderDispatch { attempt_id, .. } => attempt_id,
        _ => panic!("the tool-history turn must start a Provider request"),
    };
    let tool_item = AssistantItemId::new("summary-history-assistant").unwrap();
    let tool_call = ToolCallId::new("summary-history-call").unwrap();
    let tool_events = vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: first_attempt.clone(),
            assistant_item_id: tool_item.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: first_attempt.clone(),
            assistant_item_id: tool_item.clone(),
            fragment: "I will inspect the notes.".to_owned(),
        },
        ProviderEvent::ToolCallStarted {
            attempt_id: first_attempt.clone(),
            tool_call_id: tool_call.clone(),
            name: "read_file".to_owned(),
        },
        ProviderEvent::ToolCallFinalized {
            attempt_id: first_attempt.clone(),
            tool_call_id: tool_call.clone(),
            arguments: r#"{"path":"notes.txt"}"#.to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: first_attempt.clone(),
            assistant_item_id: tool_item.clone(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: first_attempt.clone(),
            assistant_item_ids: vec![tool_item],
            tool_call_ids: vec![tool_call],
        },
        ProviderEvent::TransportEnded {
            attempt_id: first_attempt.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: first_attempt.clone(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        },
    ];
    let RuntimeStep::ProviderDispatch {
        attempt_id: settled_attempt,
        request: ProviderRequest::Continue { .. },
    } = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            first_attempt,
            Ok(tool_events),
        )
        .unwrap()
    else {
        panic!("settling the historical Tool result continues the active turn");
    };
    driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            settled_attempt.clone(),
            Ok(final_assistant_events(
                &settled_attempt,
                "summary-history-tool-final",
                "The notes are ready.",
            )),
        )
        .unwrap();

    let final_attempt = match driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("summary-history-final-turn").unwrap(),
            "Continue with a short answer.",
        )
        .unwrap()
    {
        RuntimeStep::ProviderDispatch { attempt_id, .. } => attempt_id,
        _ => panic!("the final turn must start a Provider request"),
    };
    driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            final_attempt.clone(),
            Ok(final_assistant_events(
                &final_attempt,
                "summary-history-final-answer",
                "Done.",
            )),
        )
        .unwrap();

    driver
        .prepare_context_compaction(&journal, &mut ids, None)
        .unwrap()
        .1
}

fn final_assistant_events(
    attempt_id: &ModelAttemptId,
    item_id: &str,
    text: &str,
) -> Vec<ProviderEvent> {
    let assistant_item_id = AssistantItemId::new(item_id).unwrap();
    vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
            fragment: text.to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![assistant_item_id],
            tool_call_ids: Vec::new(),
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        },
    ]
}

const ATTACHED_TEXT: &[u8] = b"fn answer() -> u32 { 42 }\n";
const ATTACHED_IMAGE: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

#[derive(Debug)]
struct AttachmentFixtureReader;

impl ContextAttachmentReader for AttachmentFixtureReader {
    fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
        match reference.media_type() {
            "text/plain" => Ok(ATTACHED_TEXT.to_vec()),
            "image/png" => Ok(ATTACHED_IMAGE.to_vec()),
            media_type => Err(format!("unexpected fixture MIME type: {media_type}")),
        }
    }
}

fn input_attachment(path: &str, media_type: &str, bytes: &[u8], digest: u8) -> InputAttachment {
    InputAttachment::new(
        InputAttachmentPath::new(path).unwrap(),
        CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([digest; 32]),
            bytes.len() as u64,
            media_type,
            CasSensitivity::Workspace,
        )
        .unwrap(),
    )
    .unwrap()
}

fn request_with_attachments() -> ProviderRequest {
    let turn_id = TurnId::new("turn-attachments").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-attachments").unwrap();
    let ledger = [SemanticLedgerEntry::UserInputAccepted {
        turn_id,
        source: TurnInputSource::User,
        input: "Review the attached source and screenshot.".to_owned(),
        attachments: vec![
            input_attachment("src/answer.rs", "text/plain", ATTACHED_TEXT, 1),
            input_attachment(
                "/tmp/codepursuit/screenshots/result.png",
                "image/png",
                ATTACHED_IMAGE,
                2,
            ),
        ],
    }];
    let compiler = ContextCompiler::default()
        .with_attachment_reader(std::sync::Arc::new(AttachmentFixtureReader));
    ProviderRequest::Start {
        attempt_id,
        context: compiler.compile(ContextEpoch(3), &ledger).unwrap(),
    }
}

fn request_with_tool_image(operation: &str, instruction: Option<&str>) -> ProviderRequest {
    let turn_id = TurnId::new("turn-tool-image").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-tool-image").unwrap();
    let tool_call_id = ToolCallId::new("call-tool-image").unwrap();
    let effect_id = EffectId::new("effect-tool-image").unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "provider-tool-image",
            WorkspaceId::new("workspace-tool-image").unwrap(),
        )
        .unwrap(),
        operation,
        "{}",
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let proposal = ToolProposal::new(tool_call_id.clone(), operation, "{}").unwrap();
    let image_result = ToolResult::text(
        "screenshot captured",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .unwrap()
    .with_image_references(vec![ToolImageReference {
        digest: "a".repeat(64),
        size_bytes: ATTACHED_IMAGE.len() as u64,
        media_type: "image/png".to_owned(),
    }])
    .unwrap();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: "inspect this preview image".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal,
            intent: intent.clone(),
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: intent.digest().clone(),
            outcome: CanonicalToolOutcome::Effect(codepursuit_protocol::EffectToolOutcome {
                effect_id,
                outcome: EffectOutcome::Applied,
                result: Some(image_result),
            }),
        },
    ];
    let compiler = ContextCompiler::default()
        .with_attachment_reader(std::sync::Arc::new(AttachmentFixtureReader));
    let compiler = match instruction {
        Some(instruction) => compiler.with_agent_instruction(instruction).unwrap(),
        None => compiler,
    };
    ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("attempt-tool-image-request").unwrap(),
        context: compiler.compile(ContextEpoch(0), &ledger).unwrap(),
    }
}

fn json_body(adapter: &dyn NativeProviderAdapter) -> Value {
    json_body_for(adapter, &request())
}

fn json_body_for(adapter: &dyn NativeProviderAdapter, request: &ProviderRequest) -> Value {
    let encoded = adapter.encode_request(request, None).unwrap();
    serde_json::from_slice(encoded.body()).unwrap()
}

#[test]
fn summary_source_anchor_and_body_reach_all_four_native_wires() {
    use codepursuit_core::{
        ContextFragmentContent, ContextFragmentKind, ContextFragmentSource, ContextSummary,
    };

    let user = |turn: &str, text: &str| SemanticLedgerEntry::UserInputAccepted {
        turn_id: TurnId::new(turn).unwrap(),
        source: TurnInputSource::User,
        input: text.to_owned(),
        attachments: Vec::new(),
    };
    let summary_text =
        "Earlier decision: replace A.txt. αβ, <quoted>, and \\ backslash.\nSecond line.";
    let ledger = vec![
        user("covered-turn", "covered input"),
        user("outside-turn", "outside the covered range"),
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(3), 1, summary_text).unwrap(),
        },
        user("current-turn", "Keep A.txt unchanged."),
    ];
    let context = ContextCompiler::default()
        .compile(ContextEpoch(4), &ledger)
        .unwrap();
    let anchor_text = context
        .fragments()
        .iter()
        .find_map(
            |fragment| match (fragment.kind(), fragment.source(), fragment.content()) {
                (
                    ContextFragmentKind::AgentInstruction,
                    ContextFragmentSource::LedgerEntry(2),
                    ContextFragmentContent::Text(text),
                ) => Some(text.clone()),
                _ => None,
            },
        )
        .expect("the compiled summary has a text source anchor");
    assert_eq!(
        anchor_text.lines().next(),
        Some(
            r#"Context summary source: {"context_epoch":3,"summary_ledger_index":2,"covered_ledger_entries":1}"#
        )
    );
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("summary-source-wire-attempt").unwrap(),
        context,
    };
    let adapters: Vec<(&str, Box<dyn NativeProviderAdapter>)> = vec![
        (
            "responses",
            Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        ),
        (
            "deepseek_responses",
            Box::new(OpenAiResponsesAdapter::new(target("deepseek", "responses")).unwrap()),
        ),
        (
            "messages",
            Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        ),
        (
            "generate_content",
            Box::new(
                GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap(),
            ),
        ),
        (
            "chat_completions",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("deepseek", "chat_completions"),
                    ChatCompletionsDialect::DeepSeek,
                )
                .unwrap(),
            ),
        ),
    ];

    for (label, adapter) in adapters {
        let body = json_body_for(adapter.as_ref(), &request);
        let (history, current) = match label {
            "responses" | "deepseek_responses" => {
                let trusted_role = if label == "responses" {
                    "developer"
                } else {
                    "system"
                };
                assert_eq!(
                    body["input"][0],
                    json!({"role":trusted_role, "content":anchor_text.as_str()}),
                    "{label}"
                );
                (&body["input"][1], &body["input"][3])
            }
            "messages" => {
                assert_eq!(
                    body["system"],
                    json!([{"type":"text", "text":anchor_text.as_str()}]),
                    "{label}"
                );
                (&body["messages"][0], &body["messages"][2])
            }
            "generate_content" => {
                assert_eq!(
                    body["systemInstruction"]["parts"],
                    json!([{"text":anchor_text.as_str()}]),
                    "{label}"
                );
                (&body["contents"][0], &body["contents"][2])
            }
            "chat_completions" => {
                assert_eq!(
                    body["messages"][0],
                    json!({"role":"system", "content":anchor_text.as_str()}),
                    "{label}"
                );
                (&body["messages"][1], &body["messages"][3])
            }
            _ => unreachable!(),
        };
        assert_eq!(history["role"], "user", "{label}: generated summary role");
        assert_eq!(current["role"], "user", "{label}: current decision role");
        let text = |message: &Value| match label {
            "messages" => message["content"][0]["text"].clone(),
            "generate_content" => message["parts"][0]["text"].clone(),
            _ => message["content"].clone(),
        };
        assert_eq!(text(history), summary_text, "{label}");
        assert_eq!(text(current), "Keep A.txt unchanged.", "{label}");

        let estimated = crate::context_budget::estimate_payload_tokens(&body).unwrap();
        let assessed = adapter
            .context_budget_consumer(None, None)
            .unwrap()
            .assess(crate::request::request_context(&request).unwrap())
            .unwrap()
            .estimated_tokens();
        assert_eq!(assessed, estimated, "{label}: encoded request budget");
        let mut without_anchor = body.clone();
        let instructions = match label {
            "responses" | "deepseek_responses" => &mut without_anchor["input"],
            "messages" => &mut without_anchor["system"],
            "generate_content" => &mut without_anchor["systemInstruction"]["parts"],
            "chat_completions" => &mut without_anchor["messages"],
            _ => unreachable!(),
        };
        instructions.as_array_mut().unwrap().remove(0);
        let without_anchor =
            crate::context_budget::estimate_payload_tokens(&without_anchor).unwrap();
        assert!(
            estimated > without_anchor,
            "{label}: anchor must be charged"
        );
    }
}

#[test]
fn custom_streaming_usage_opt_in_survives_model_selection_and_reads_trailer() {
    let adapter = ChatCompletionsAdapter::new(
        target("custom", "chat_completions"),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();
    assert!(json_body(&adapter).get("stream_options").is_none());
    let mut enabled = adapter.include_streaming_usage(true);
    enabled
        .select_model(
            ProviderModelIdentity::new("custom-selected").unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        json_body(&enabled)["stream_options"],
        json!({"include_usage":true})
    );
    let frames = [
        json!({"id":"usage-reply","model":"custom-selected","choices":[{"index":0,"delta":{"role":"assistant","content":"Done"},"finish_reason":null}]}),
        json!({"id":"usage-reply","model":"custom-selected","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"id":"usage-reply","model":"custom-selected","choices":[],"usage":{"prompt_tokens":17,"completion_tokens":3,"total_tokens":20}}),
    ];
    let mut wire = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect::<String>();
    wire.push_str("data: [DONE]\n\n");
    let events = enabled.normalize(
        &ModelAttemptId::new("usage-trailer").unwrap(),
        &[wire.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    let usage = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        })
        .expect("empty-choices trailer carries final usage");
    assert_eq!(
        (
            usage.input_tokens(),
            usage.output_tokens(),
            usage.total_tokens()
        ),
        (Some(17), Some(3), Some(20))
    );
    assert_eq!(
        usage.source(),
        codepursuit_core::UsageSource::ProviderReported
    );
    assert_eq!(usage.finality(), codepursuit_core::UsageFinality::Final);
}

#[test]
fn gemini_generate_content_does_not_send_candidate_count() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let body = json_body(&adapter);
    assert!(body["generationConfig"].get("candidateCount").is_none());
}

#[test]
fn gemini_thinking_controls_are_exact_and_mutually_exclusive() {
    let mut adapter =
        GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let default = json_body(&adapter);
    assert!(default.get("generationConfig").is_none());

    adapter
        .select_model(
            ProviderModelIdentity::new("future-gemini-model").unwrap(),
            None,
            None,
            Some(crate::GeminiThinking::level("future_level").unwrap()),
        )
        .unwrap();
    let level = json_body(&adapter);
    assert_eq!(
        level["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "future_level"
    );
    assert!(
        level["generationConfig"]["thinkingConfig"]
            .get("thinkingBudget")
            .is_none()
    );
    assert!(
        level["generationConfig"]["thinkingConfig"]
            .get("includeThoughts")
            .is_none()
    );
    assert!(level["generationConfig"].get("maxOutputTokens").is_none());

    for budget in [0, -1, 12_345] {
        adapter
            .select_model(
                ProviderModelIdentity::new("future-gemini-model").unwrap(),
                None,
                None,
                Some(crate::GeminiThinking::budget(budget).unwrap()),
            )
            .unwrap();
        let body = json_body(&adapter);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            budget
        );
        assert!(
            body["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );
    }
    assert!(crate::GeminiThinking::budget(-2).is_err());
    assert!(crate::GeminiThinking::level("bad token!").is_err());
}

fn assert_wire_safe_tool_name(wire_name: &str, canonical_name: &str) {
    assert_ne!(wire_name, canonical_name);
    assert!(wire_name.len() <= 64);
    assert!(
        wire_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    );
}

#[test]
fn local_rewind_history_encodes_as_notices_on_each_native_surface() {
    let call = ToolCallId::new("local-rewind-call").unwrap();
    let attempt = ModelAttemptId::new("local-rewind-attempt").unwrap();
    let turn = TurnId::new("local-rewind-turn").unwrap();
    let effect = EffectId::new("local-rewind-effect").unwrap();
    let intent = ToolIntent::new(
        call.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID,
            WorkspaceId::new("workspace").unwrap(),
        )
        .unwrap(),
        codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1,
        "skein-managed-mutation-intent-v1\nnot JSON",
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            effect.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn.clone(),
                    source: codepursuit_core::TurnInputSource::User,
                    input: "rewind to checkpoint before-the-edit".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: call.clone(),
                    proposal: ToolProposal::new(
                        call.clone(),
                        intent.normalized_operation(),
                        intent.normalized_arguments(),
                    )
                    .unwrap(),
                    intent: intent.clone(),
                },
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id: turn,
                    attempt_id: attempt.clone(),
                    tool_call_id: call,
                    intent_digest: intent.digest().clone(),
                    outcome: CanonicalToolOutcome::Effect(
                        codepursuit_protocol::EffectToolOutcome {
                            effect_id: effect,
                            outcome: codepursuit_protocol::EffectOutcome::Applied,
                            result: None,
                        },
                    ),
                },
            ],
        )
        .unwrap();
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("after-rewind").unwrap(),
        context,
    };
    let adapters: Vec<Box<dyn NativeProviderAdapter>> = vec![
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
    ];
    for adapter in adapters {
        let body = json_body_for(adapter.as_ref(), &request);
        let encoded = body.to_string();
        assert!(
            !encoded.contains("skein-managed-mutation-intent-v1"),
            "{encoded}"
        );
        assert!(encoded.to_lowercase().contains("applied"), "{encoded}");
        for field in [
            "function_call",
            "function_call_output",
            "tool_calls",
            "tool_use",
            "tool_result",
            "functionCall",
            "functionResponse",
        ] {
            assert!(
                !encoded.contains(field),
                "local rewind must not use {field}: {encoded}"
            );
        }
    }
}

#[test]
fn chat_completions_replays_an_undeclared_call_with_its_rejection() {
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let call_id = ToolCallId::new("unknown-call").unwrap();
    let attempt_id = ModelAttemptId::new("unknown-attempt").unwrap();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[SemanticLedgerEntry::ToolProposalRejected {
                turn_id: TurnId::new("unknown-turn").unwrap(),
                attempt_id: attempt_id.clone(),
                tool_call_id: call_id.clone(),
                proposal: ToolProposal::new(call_id, "unknown_tool", "{}").unwrap(),
                message: "unknown operation: unknown_tool".to_owned(),
            }],
        )
        .unwrap();
    let body = json_body_for(
        &adapter,
        &ProviderRequest::Start {
            attempt_id,
            context,
        },
    );
    assert_eq!(
        body["messages"][0]["tool_calls"][0]["function"]["name"],
        "unknown_tool"
    );
    assert!(
        body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("unknown operation: unknown_tool")
    );
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["function"]["name"], "read_file");
}

#[test]
fn chat_completions_maps_canonical_tool_names_to_wire_safe_names() {
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![
        ProviderToolDefinition::new(
            "workspace.read",
            "Read one workspace file",
            json!({
                "type":"object",
                "properties":{"path":{"type":"string"}},
                "required":["path"],
            }),
        )
        .unwrap(),
    ]);
    let request = request_with_operation("workspace.read");
    let body: Value =
        serde_json::from_slice(adapter.encode_request(&request, None).unwrap().body()).unwrap();
    let wire_name = body["tools"][0]["function"]["name"].as_str().unwrap();
    assert_eq!(wire_name, "workspace_read");

    let adapter_with_unrelated_tool = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![
        named_tool_definition("unrelated.tool"),
        named_tool_definition("workspace.read"),
    ]);
    let body_with_unrelated_tool = json_body_for(&adapter_with_unrelated_tool, &request);
    assert_eq!(
        body_with_unrelated_tool["tools"][1]["function"]["name"],
        wire_name
    );

    let historical_tool_calls = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message.get("tool_calls"))
        .flat_map(|tool_calls| tool_calls.as_array().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(historical_tool_calls.len(), 2);
    for tool_call in historical_tool_calls {
        assert_eq!(tool_call["function"]["name"].as_str(), Some(wire_name));
    }
    assert_ne!(wire_name, "workspace.read");
    assert!(wire_name.len() <= 64);
    assert!(
        wire_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    );

    let stream = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "id":"deepseek-wire-tool",
            "model":"deepseek-fixture-model-v1",
            "choices":[{
                "index":0,
                "delta":{
                    "role":"assistant",
                    "tool_calls":[{
                        "index":0,
                        "id":"call-wire-tool",
                        "type":"function",
                        "function":{
                            "name":wire_name,
                            "arguments":"{\"path\":\"demo.txt\"}"
                        }
                    }]
                },
                "finish_reason":"tool_calls"
            }]
        })
    );
    let events = adapter.normalize(
        &ModelAttemptId::new("attempt-wire-response").unwrap(),
        &[stream.into_bytes()],
        crate::NativeTransportEnd::CleanEof,
    );
    assert!(events.iter().any(|event| matches!(
        event,
        codepursuit_core::ProviderEvent::ToolCallStarted { name, .. }
            if name == "workspace.read"
    )));
}

#[test]
fn chat_completions_restores_history_only_tool_name_when_normalizing_follow_up() {
    let prior_turn = TurnId::new("goal-report-prior-turn").unwrap();
    let follow_up_turn = TurnId::new("goal-report-follow-up-turn").unwrap();
    let report_call = ToolCallId::new("goal-report-prior-call").unwrap();
    let request_attempt = ModelAttemptId::new("goal-report-follow-up-attempt").unwrap();
    let report_arguments = r#"{"schema_version":1,"status":"complete","reason":"finished"}"#;
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: prior_turn.clone(),
                    source: TurnInputSource::Goal,
                    input: "finish the requested task".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::ToolProposalRejected {
                    turn_id: prior_turn,
                    attempt_id: ModelAttemptId::new("goal-report-prior-attempt").unwrap(),
                    tool_call_id: report_call.clone(),
                    proposal: ToolProposal::new(
                        report_call,
                        codepursuit_core::GOAL_REPORT_OPERATION,
                        report_arguments,
                    )
                    .unwrap(),
                    message: "prior Goal report was recorded".to_owned(),
                },
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: follow_up_turn,
                    source: TurnInputSource::User,
                    input: "please continue with a separate request".to_owned(),
                    attachments: Vec::new(),
                },
            ],
        )
        .unwrap();
    let request = ProviderRequest::Start {
        attempt_id: request_attempt.clone(),
        context,
    };
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(vec![named_tool_definition("workspace.read")]);
    let encoded: Value =
        serde_json::from_slice(adapter.encode_request(&request, None).unwrap().body()).unwrap();
    assert_eq!(encoded["tools"].as_array().unwrap().len(), 1);
    let history_wire_name = encoded["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message.get("tool_calls"))
        .flat_map(|calls| calls.as_array().unwrap())
        .find(|call| call["id"] == "goal-report-prior-call")
        .unwrap()["function"]["name"]
        .as_str()
        .unwrap();
    assert_eq!(history_wire_name, "agent_goal_report");

    let stream = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "id":"goal-report-follow-up-response",
            "model":"deepseek-fixture-model-v1",
            "choices":[{
                "index":0,
                "delta":{
                    "role":"assistant",
                    "tool_calls":[{
                        "index":0,
                        "id":"goal-report-repeat-call",
                        "type":"function",
                        "function":{
                            "name":history_wire_name,
                            "arguments":report_arguments,
                        }
                    },{
                        "index":1,
                        "id":"unknown-tool-call",
                        "type":"function",
                        "function":{
                            "name":"agent_unknown_tool",
                            "arguments":"{}",
                        }
                    }]
                },
                "finish_reason":"tool_calls"
            }]
        })
    );
    let events = adapter.normalize_for_request(
        &request,
        &request_attempt,
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            ProviderEvent::ToolCallStarted { name, .. }
                if name == codepursuit_core::GOAL_REPORT_OPERATION
        )),
        "normalized history follow-up events: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            ProviderEvent::ToolCallStarted { name, .. } if name == "agent_unknown_tool"
        )),
        "unmapped provider tools stay unmapped: {events:?}"
    );
}

#[test]
fn anthropic_maps_canonical_and_mcp_tool_names_through_history_and_response() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages"))
        .unwrap()
        .tools(vec![
            named_tool_definition("workspace.read"),
            named_tool_definition("mcp.demo.search"),
        ]);
    let request = request_with_operation("workspace.read");
    let body = json_body_for(&adapter, &request);
    let workspace_wire = body["tools"][0]["name"].as_str().unwrap();
    let mcp_wire = body["tools"][1]["name"].as_str().unwrap();
    assert_wire_safe_tool_name(workspace_wire, "workspace.read");
    assert_wire_safe_tool_name(mcp_wire, "mcp.demo.search");
    let historical_tool_uses = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap().iter())
        .filter(|block| block["type"].as_str() == Some("tool_use"))
        .collect::<Vec<_>>();
    assert_eq!(historical_tool_uses.len(), 2);
    for tool_use in historical_tool_uses {
        assert_eq!(tool_use["name"].as_str(), Some(workspace_wire));
    }

    let stream = [
        json!({"type":"message_start","message":{"id":"anthropic-wire-message","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"anthropic-wire-call","name":workspace_wire,"input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"demo.txt\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]
    .into_iter()
    .map(|value| {
        let event_type = value["type"].as_str().unwrap();
        format!("event: {event_type}\ndata: {value}\n\n")
    })
    .collect::<String>();
    let events = adapter.normalize(
        &ModelAttemptId::new("anthropic-wire-attempt").unwrap(),
        &[stream.into_bytes()],
        crate::NativeTransportEnd::CleanEof,
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallStarted { name, .. } if name == "workspace.read"
    )));
}

#[test]
fn gemini_maps_canonical_and_mcp_tool_names_through_history_and_response() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
        .unwrap()
        .tools(vec![
            named_tool_definition("workspace.read"),
            named_tool_definition("mcp.demo.search"),
        ]);
    let request = request_with_operation("mcp.demo.search");
    let body = json_body_for(&adapter, &request);
    let declarations = body["tools"][0]["functionDeclarations"].as_array().unwrap();
    let workspace_wire = declarations[0]["name"].as_str().unwrap();
    let mcp_wire = declarations[1]["name"].as_str().unwrap();
    assert_wire_safe_tool_name(workspace_wire, "workspace.read");
    assert_wire_safe_tool_name(mcp_wire, "mcp.demo.search");
    let historical_parts = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap().iter())
        .collect::<Vec<_>>();
    let historical_calls = historical_parts
        .iter()
        .filter_map(|part| part.get("functionCall"))
        .collect::<Vec<_>>();
    let historical_responses = historical_parts
        .iter()
        .filter_map(|part| part.get("functionResponse"))
        .collect::<Vec<_>>();
    assert_eq!(historical_calls.len(), 2);
    assert_eq!(historical_responses.len(), 2);
    for call in historical_calls {
        assert_eq!(call["name"].as_str(), Some(mcp_wire));
    }
    for response in historical_responses {
        assert_eq!(response["name"].as_str(), Some(mcp_wire));
    }

    let stream = format!(
        "data: {}\n\n",
        json!({
            "responseId":"gemini-wire-response",
            "candidates":[{"index":0,"content":{"parts":[{"functionCall":{"id":"gemini-wire-call","name":mcp_wire,"args":{"query":"demo"}}}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}
        })
    );
    let events = adapter.normalize(
        &ModelAttemptId::new("gemini-wire-attempt").unwrap(),
        &[stream.into_bytes()],
        crate::NativeTransportEnd::CleanEof,
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallStarted { name, .. } if name == "mcp.demo.search"
    )));
}

#[test]
fn openai_replays_all_native_output_in_identity_and_tool_order() {
    let turn_id = TurnId::new("openai-replay-turn").unwrap();
    let attempt_id = ModelAttemptId::new("openai-replay-attempt").unwrap();
    let first_assistant_id = AssistantItemId::new("openai-message-one").unwrap();
    let second_assistant_id = AssistantItemId::new("openai-message-two").unwrap();
    let first_call_id = ToolCallId::new("openai-call-one").unwrap();
    let second_call_id = ToolCallId::new("openai-call-two").unwrap();
    let principal = || {
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "openai-replay",
            WorkspaceId::new("openai-replay-workspace").unwrap(),
        )
        .unwrap()
    };
    let first_intent = ToolIntent::new(
        first_call_id.clone(),
        principal(),
        "read_file",
        r#"{"path":"one.txt"}"#,
        vec!["one.txt".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("openai-replay-effect-one").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let second_intent = ToolIntent::new(
        second_call_id.clone(),
        principal(),
        "read_file",
        r#"{"path":"two.txt"}"#,
        vec!["two.txt".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("openai-replay-effect-two").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let native_output = vec![
        json!({
            "id": first_assistant_id.as_str(),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "phase": "commentary",
            "content": [{"type":"output_text","text":"same visible"}],
            "created_by": "output-only"
        }),
        json!({
            "id": second_assistant_id.as_str(),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "phase": "final_answer",
            "content": [{"type":"output_text","text":"same visible"}]
        }),
        json!({
            "id": "openai-reasoning",
            "type": "reasoning",
            "summary": [],
            "encrypted_content": "encrypted-replay"
        }),
        json!({
            "id": "openai-function-one",
            "type": "function_call",
            "call_id": first_call_id.as_str(),
            "name": "read_file",
            "arguments": r#"{"path":"one.txt"}"#
        }),
        json!({
            "id": "openai-function-two",
            "type": "function_call",
            "call_id": second_call_id.as_str(),
            "name": "read_file",
            "arguments": r#"{"path":"two.txt"}"#
        }),
    ];
    let continuation = bound_history(
        target("openai", "responses"),
        encode_openai_continuation(
            attempt_id.as_str(),
            &first_assistant_id,
            native_output.clone(),
        )
        .unwrap(),
    );
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "replay the native response".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            assistant_item_id: first_assistant_id,
            text: "same visible".to_owned(),
            continuation: Some(continuation),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            assistant_item_id: second_assistant_id,
            text: "same visible".to_owned(),
            continuation: None,
        },
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: first_call_id.clone(),
            proposal: ToolProposal::new(
                first_call_id.clone(),
                "read_file",
                r#"{"path":"one.txt"}"#,
            )
            .unwrap(),
            intent: first_intent,
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: first_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("openai-replay-intent-one").unwrap(),
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::AuthorizationDenied,
            }),
        },
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: second_call_id.clone(),
            proposal: ToolProposal::new(
                second_call_id.clone(),
                "read_file",
                r#"{"path":"two.txt"}"#,
            )
            .unwrap(),
            intent: second_intent,
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id: attempt_id.clone(),
            tool_call_id: second_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("openai-replay-intent-two").unwrap(),
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::AuthorizationDenied,
            }),
        },
    ];
    let alias_target = ProviderTargetV1::new(
        ProviderKind::new("openai").unwrap(),
        ProviderEndpointV1::new("https://api.openai.com", "/v1", "direct").unwrap(),
        AccountProfileIdentity::profile("account").unwrap(),
        ProviderApiSurfaceV1::new("responses", "responses-v1").unwrap(),
        ProviderModelIdentity::new("gpt-4o").unwrap(),
        ProviderTransportOptionsFingerprint::new("wire").unwrap(),
    );
    let exact = alias_target.with_model(ProviderModelIdentity::new("gpt-4o-2024-08-06").unwrap());
    let mut alias_ledger = ledger.clone();
    let SemanticLedgerEntry::FinalAssistantItemCommitted {
        continuation: Some(state),
        ..
    } = &mut alias_ledger[1]
    else {
        panic!()
    };
    *state = bound_history(exact.clone(), state.clone());
    let request_for = |ledger: &[SemanticLedgerEntry]| ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("alias-next").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(0), ledger)
            .unwrap(),
    };
    let alias = OpenAiResponsesAdapter::new(alias_target)
        .unwrap()
        .tools(vec![tool_definition()]);
    let exact_adapter = OpenAiResponsesAdapter::new(exact.clone())
        .unwrap()
        .tools(vec![tool_definition()]);
    let protected = request_for(&alias_ledger);
    assert!(alias.encode_request(&protected, None).is_err());
    assert!(
        json_body_for(&exact_adapter, &protected)
            .to_string()
            .contains("encrypted-replay")
    );
    let SemanticLedgerEntry::FinalAssistantItemCommitted {
        continuation: Some(state),
        assistant_item_id,
        ..
    } = &mut alias_ledger[1]
    else {
        panic!()
    };
    let public_output = native_output
        .iter()
        .filter(|item| item["type"] != "reasoning")
        .cloned()
        .collect();
    *state = bound_history(
        exact,
        encode_openai_continuation(attempt_id.as_str(), assistant_item_id, public_output).unwrap(),
    );
    let public = json_body_for(&alias, &request_for(&alias_ledger));
    assert_eq!(public["model"], "gpt-4o");
    let input = public["input"].as_array().unwrap();
    for id in ["openai-call-one", "openai-call-two"] {
        assert_eq!(
            input
                .iter()
                .filter(|item| item["call_id"] == id && item["type"] == "function_call")
                .count(),
            1
        );
        assert_eq!(
            input
                .iter()
                .filter(|item| item["call_id"] == id && item["type"] == "function_call_output")
                .count(),
            1
        );
    }
    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses"))
        .unwrap()
        .tools(vec![tool_definition()]);
    let request = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("openai-replay-next").unwrap(),
        context,
    };
    let body = json_body_for(&adapter, &request);
    let next = OpenAiResponsesAdapter::new(
        target("openai", "responses")
            .with_model(ProviderModelIdentity::new("other-model").unwrap()),
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let public = json_body_for(&next, &request);
    let items = public["input"].as_array().unwrap();
    assert_eq!(items.len(), 7);
    assert_eq!(
        items[1],
        json!({"role":"assistant","content":"same visible"})
    );
    assert_eq!(items[2], items[1]);
    assert!(!public.to_string().contains("encrypted-replay"));
    assert_eq!(items[3]["type"], "function_call");
    assert_eq!(items[4]["type"], "function_call");
    assert_eq!(items[5]["type"], "function_call_output");
    assert_eq!(items[6]["type"], "function_call_output");
    for id in ["openai-call-one", "openai-call-two"] {
        let pair = items
            .iter()
            .filter(|item| item["call_id"] == id)
            .collect::<Vec<_>>();
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[0]["type"], "function_call");
        assert_eq!(pair[1]["type"], "function_call_output");
        assert!(pair[0].get("id").is_none());
    }
    assert_eq!(body["store"], false);
    assert!(body.get("reasoning").is_none());
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 8);
    assert_eq!(input[1]["id"], native_output[0]["id"]);
    assert_eq!(input[1]["phase"], native_output[0]["phase"]);
    assert_eq!(input[1]["content"], native_output[0]["content"]);
    assert_eq!(input[2], native_output[1]);
    assert_eq!(input[3], native_output[2]);
    assert_eq!(input[4], native_output[3]);
    assert_eq!(input[5], native_output[4]);
    assert!(input[1].get("created_by").is_none());
    assert_eq!(input[6]["type"], "function_call_output");
    assert_eq!(input[6]["call_id"], "openai-call-one");
    assert_eq!(input[7]["type"], "function_call_output");
    assert_eq!(input[7]["call_id"], "openai-call-two");
}

#[test]
fn openai_replays_repeated_call_ids_by_attempt_identity() {
    let turn_id = TurnId::new("openai-repeated-turn").unwrap();
    let first_attempt = ModelAttemptId::new("openai-repeated-attempt-one").unwrap();
    let second_attempt = ModelAttemptId::new("openai-repeated-attempt-two").unwrap();
    let first_assistant = AssistantItemId::new("openai-repeated-assistant-one").unwrap();
    let second_assistant = AssistantItemId::new("openai-repeated-assistant-two").unwrap();
    let reused_call = ToolCallId::new("openai-repeated-call").unwrap();
    let first_output = vec![
        json!({
            "id": first_assistant.as_str(),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type":"output_text","text":"first"}]
        }),
        json!({
            "id": "openai-repeated-function-one",
            "type": "function_call",
            "call_id": reused_call.as_str(),
            "name": "read_file",
            "arguments": r#"{"path":"one.txt"}"#
        }),
    ];
    let second_output = vec![
        json!({
            "id": second_assistant.as_str(),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type":"output_text","text":"second"}]
        }),
        json!({
            "id": "openai-repeated-function-two",
            "type": "function_call",
            "call_id": reused_call.as_str(),
            "name": "read_file",
            "arguments": r#"{"path":"two.txt"}"#
        }),
    ];
    let first_continuation = bound_history(
        target("openai", "responses"),
        encode_openai_continuation(
            first_attempt.as_str(),
            &first_assistant,
            first_output.clone(),
        )
        .unwrap(),
    );
    let second_continuation = bound_history(
        target("openai", "responses"),
        encode_openai_continuation(
            second_attempt.as_str(),
            &second_assistant,
            second_output.clone(),
        )
        .unwrap(),
    );
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "repeat the call id across attempts".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: first_attempt.clone(),
            assistant_item_id: first_assistant,
            text: "first".to_owned(),
            continuation: Some(first_continuation),
        },
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id: turn_id.clone(),
            attempt_id: first_attempt,
            tool_call_id: reused_call.clone(),
            proposal: ToolProposal::new(reused_call.clone(), "read_file", r#"{"path":"one.txt"}"#)
                .unwrap(),
            message: "first rejection".to_owned(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn_id.clone(),
            attempt_id: second_attempt.clone(),
            assistant_item_id: second_assistant,
            text: "second".to_owned(),
            continuation: Some(second_continuation),
        },
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id,
            attempt_id: second_attempt,
            tool_call_id: reused_call.clone(),
            proposal: ToolProposal::new(reused_call.clone(), "read_file", r#"{"path":"two.txt"}"#)
                .unwrap(),
            message: "second rejection".to_owned(),
        },
    ];
    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let body = json_body_for(
        &adapter,
        &ProviderRequest::Continue {
            attempt_id: ModelAttemptId::new("openai-repeated-next").unwrap(),
            context,
        },
    );
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 7);
    assert_eq!(input[1]["id"], first_output[0]["id"]);
    assert_eq!(input[2]["arguments"], first_output[1]["arguments"]);
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], reused_call.as_str());
    assert_eq!(input[4]["id"], second_output[0]["id"]);
    assert_eq!(input[5]["arguments"], second_output[1]["arguments"]);
    assert_eq!(input[6]["type"], "function_call_output");
    assert_eq!(input[6]["call_id"], reused_call.as_str());
}

#[test]
fn gemini_replays_native_signed_parts_without_duplicate_canonical_call() {
    let turn_id = TurnId::new("gemini-replay-turn").unwrap();
    let attempt_id = ModelAttemptId::new("gemini-replay-attempt").unwrap();
    let call_id = ToolCallId::new("gemini-replay-call").unwrap();
    let second_call_id = ToolCallId::new("gemini-replay-call-2").unwrap();
    let operation = "read_file";
    let arguments = r#"{"path":"A"}"#;
    let second_arguments = r#"{"path":"B"}"#;
    let principal = ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        "gemini-replay",
        WorkspaceId::new("gemini-replay-workspace").unwrap(),
    )
    .unwrap();
    let intent = ToolIntent::new(
        call_id.clone(),
        principal,
        operation,
        arguments,
        vec!["A".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("gemini-replay-effect").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let continuation = serde_json::to_string(&json!({
        "schema":"skein.gemini.generate_content.parts.v1",
        "attemptId":attempt_id.as_str(),
        "parts":[
            {"text":"signed visible", "thoughtSignature":"signature-text"},
            {"functionCall":{"id":call_id.as_str(),"name":"read_file","args":{"path":"A"}},"thoughtSignature":"signature-call"},
            {"functionCall":{"name":"read_file","args":{"path":"B"}}},
            {"text":" after", "thoughtSignature":"signature-after"},
            {"thought":true,"text":"hidden thought"}
        ],
        "toolCalls":[
            {"partIndex":1,"canonicalId":call_id.as_str(),"canonicalName":"read_file"},
            {"partIndex":2,"canonicalId":second_call_id.as_str(),"canonicalName":"read_file"}
        ]
    }))
    .unwrap();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn_id.clone(),
                    source: codepursuit_core::TurnInputSource::User,
                    input: "use the file".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: AssistantItemId::new("gemini-replay-assistant").unwrap(),
                    text: "signed visible after".to_owned(),
                    continuation: Some(bound_history(
                        target("gemini", "generate_content"),
                        AssistantContinuation::new(continuation),
                    )),
                },
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id.clone(),
                    proposal: ToolProposal::new(call_id.clone(), operation, arguments).unwrap(),
                    intent,
                },
                SemanticLedgerEntry::ToolProposalRejected {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: second_call_id.clone(),
                    proposal: ToolProposal::new(
                        second_call_id.clone(),
                        operation,
                        second_arguments,
                    )
                    .unwrap(),
                    message: "interrupted before tool intent was recorded".to_owned(),
                },
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id,
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id.clone(),
                    intent_digest: codepursuit_core::IntentDigest::new("gemini-replay-intent")
                        .unwrap(),
                    outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                        reason: ToolNotExecutedReason::AuthorizationDenied,
                    }),
                },
            ],
        )
        .unwrap();
    let request = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("gemini-replay-next").unwrap(),
        context,
    };
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
        .unwrap()
        .tools(vec![tool_definition()]);
    let body = json_body_for(&adapter, &request);
    let next = GeminiGenerateContentAdapter::new(
        target("gemini", "generate_content")
            .with_model(ProviderModelIdentity::new("other-model").unwrap()),
    )
    .unwrap()
    .tools(vec![tool_definition()]);
    let public = json_body_for(&next, &request);
    assert!(!public.to_string().contains("thoughtSignature"));
    assert!(!public.to_string().contains("hidden thought"));
    assert_eq!(
        public["contents"][1]["parts"][0],
        json!({"text":"signed visible"})
    );
    assert_eq!(
        public["contents"][1]["parts"],
        json!([
            {"text":"signed visible"},
            {"functionCall":{"id":call_id.as_str(),"name":"read_file","args":{"path":"A"}}},
            {"functionCall":{"name":"read_file","args":{"path":"B"}}},
            {"text":" after"}
        ])
    );
    assert_eq!(public["contents"][2], body["contents"][2]);
    assert_eq!(public["contents"].as_array().unwrap().len(), 3);
    let model_contents = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|content| content["role"] == "model")
        .collect::<Vec<_>>();
    assert_eq!(model_contents.len(), 1);
    assert_eq!(
        model_contents[0]["parts"],
        json!([
            {"text":"signed visible", "thoughtSignature":"signature-text"},
            {"functionCall":{"id":call_id.as_str(),"name":"read_file","args":{"path":"A"}},"thoughtSignature":"signature-call"},
            {"functionCall":{"name":"read_file","args":{"path":"B"}}},
            {"text":" after", "thoughtSignature":"signature-after"},
            {"thought":true,"text":"hidden thought"}
        ])
    );
    let function_calls = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap())
        .filter(|part| part.get("functionCall").is_some())
        .count();
    assert_eq!(function_calls, 2);
    let function_responses = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap())
        .filter(|part| part.get("functionResponse").is_some())
        .collect::<Vec<_>>();
    assert_eq!(function_responses.len(), 2);
    let response_contents = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|content| {
            content["role"] == "user"
                && content["parts"].as_array().is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part.get("functionResponse").is_some())
                })
        })
        .collect::<Vec<_>>();
    assert_eq!(response_contents.len(), 1);
    assert_eq!(response_contents[0]["parts"].as_array().unwrap().len(), 2);
    assert_eq!(
        function_responses[0]["functionResponse"]["id"],
        call_id.as_str()
    );
    assert!(
        function_responses[1]["functionResponse"]
            .get("id")
            .is_none()
    );
}

#[test]
fn gemini_normalized_parts_survive_context_compilation_and_request_replay() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
        .unwrap()
        .tools(vec![tool_definition()]);
    let attempt_id = ModelAttemptId::new("gemini-normalized-attempt").unwrap();
    let call_id = ToolCallId::new("gemini-normalized-call").unwrap();
    let stream = format!(
        "data: {}\n\n",
        json!({
            "responseId":"gemini-normalized-response",
            "candidates":[{"index":0,"content":{"role":"model","parts":[
                {"text":"signed visible","thoughtSignature":"sig-text"},
                {"functionCall":{"id":call_id.as_str(),"name":"read_file","args":{"path":"A"}},"thoughtSignature":"sig-call"},
                {"text":"","thoughtSignature":"sig-empty"}
            ]},"finishReason":"STOP"}]
        })
    );
    let events = adapter.normalize(
        &attempt_id,
        &[stream.into_bytes()],
        crate::NativeTransportEnd::CleanEof,
    );
    let continuation = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantContinuation { continuation, .. } => Some(continuation.clone()),
            _ => None,
        })
        .expect("completed Gemini model parts must have a native continuation");
    let carrier: Value = serde_json::from_str(continuation.as_str()).unwrap();
    assert_eq!(carrier["parts"].as_array().unwrap().len(), 3);
    assert_eq!(carrier["parts"][2]["text"], "");
    assert_eq!(carrier["parts"][2]["thoughtSignature"], "sig-empty");
    assert!(!format!("{events:?}").contains("sig-call"));

    let turn_id = TurnId::new("gemini-normalized-turn").unwrap();
    let principal = ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        "gemini-normalized",
        WorkspaceId::new("gemini-normalized-workspace").unwrap(),
    )
    .unwrap();
    let arguments = r#"{"path":"A"}"#;
    let intent = ToolIntent::new(
        call_id.clone(),
        principal,
        "read_file",
        arguments,
        vec!["A".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("gemini-normalized-effect").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn_id.clone(),
                    source: codepursuit_core::TurnInputSource::User,
                    input: "use the file".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: AssistantItemId::new("gemini-normalized-assistant").unwrap(),
                    text: "signed visible".to_owned(),
                    continuation: Some(continuation),
                },
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id.clone(),
                    proposal: ToolProposal::new(call_id.clone(), "read_file", arguments).unwrap(),
                    intent,
                },
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id,
                    attempt_id,
                    tool_call_id: call_id,
                    intent_digest: codepursuit_core::IntentDigest::new("gemini-normalized-intent")
                        .unwrap(),
                    outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                        reason: ToolNotExecutedReason::AuthorizationDenied,
                    }),
                },
            ],
        )
        .unwrap();
    let body = json_body_for(
        &adapter,
        &ProviderRequest::Continue {
            attempt_id: ModelAttemptId::new("gemini-normalized-next").unwrap(),
            context,
        },
    );
    assert_eq!(
        body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|content| content["role"] == "model")
            .unwrap()["parts"],
        carrier["parts"]
    );
}

#[test]
fn summary_requests_omit_new_tool_advertisements_and_preserve_tool_history() {
    let adapters: Vec<(Box<dyn NativeProviderAdapter>, &str)> = vec![
        (
            Box::new(
                ChatCompletionsAdapter::new(
                    target("deepseek", "chat_completions"),
                    ChatCompletionsDialect::DeepSeek,
                )
                .unwrap()
                .tools(vec![tool_definition()]),
            ),
            "chat_completions",
        ),
        (
            Box::new(
                OpenAiResponsesAdapter::new(target("openai", "responses"))
                    .unwrap()
                    .tools(vec![tool_definition()]),
            ),
            "openai_responses",
        ),
        (
            Box::new(
                AnthropicMessagesAdapter::new(target("anthropic", "messages"))
                    .unwrap()
                    .tools(vec![tool_definition()]),
            ),
            "anthropic_messages",
        ),
        (
            Box::new(
                GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
                    .unwrap()
                    .tools(vec![tool_definition()]),
            ),
            "gemini_generate_content",
        ),
    ];
    let summary_consumer = adapters[0].0.context_budget_consumer(None, None).unwrap();
    let summary_request = compaction_summary_request(summary_consumer);
    let summary_context = match &summary_request {
        ProviderRequest::Start { context, .. } => context,
        ProviderRequest::Continue { .. } => unreachable!(),
        ProviderRequest::NativeContinuation { .. } => {
            unreachable!("the summary fixture constructs a context request")
        }
    };
    let normal_request = request();
    let normal_context = match &normal_request {
        ProviderRequest::Start { context, .. } => context,
        ProviderRequest::Continue { .. } => unreachable!(),
        ProviderRequest::NativeContinuation { .. } => {
            unreachable!("the normal fixture constructs a context request")
        }
    };
    assert_eq!(summary_context.budget_mode(), ContextBudgetMode::Summary);
    assert_eq!(normal_context.budget_mode(), ContextBudgetMode::Normal);

    for (adapter, label) in adapters {
        let normal_encoded = adapter.encode_request(&normal_request, None).unwrap();
        let summary_encoded = adapter.encode_request(&summary_request, None).unwrap();
        let normal: Value = serde_json::from_slice(normal_encoded.body()).unwrap();
        let summary: Value = serde_json::from_slice(summary_encoded.body()).unwrap();

        assert!(normal.get("tools").is_some(), "{label}: {normal}");
        assert!(summary.get("tools").is_none(), "{label}: {summary}");
        assert!(summary.get("tool_choice").is_none(), "{label}: {summary}");
        assert!(
            summary.get("parallel_tool_calls").is_none(),
            "{label}: {summary}"
        );
        match label {
            "chat_completions" => {
                assert_eq!(normal["tool_choice"], "auto");
                let messages = summary["messages"].as_array().unwrap();
                let calls = messages
                    .iter()
                    .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
                    .collect::<Vec<_>>();
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["function"]["name"], "read_file");
                assert_eq!(
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count(),
                    1
                );
            }
            "openai_responses" => {
                assert_eq!(normal["tool_choice"], "auto");
                assert_eq!(normal["parallel_tool_calls"], true);
                let input = summary["input"].as_array().unwrap();
                let calls = input
                    .iter()
                    .filter(|item| item["type"] == "function_call")
                    .collect::<Vec<_>>();
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["name"], "read_file");
                assert_eq!(
                    input
                        .iter()
                        .filter(|item| item["type"] == "function_call_output")
                        .count(),
                    1
                );
            }
            "anthropic_messages" => {
                assert_eq!(normal["tool_choice"], json!({"type":"auto"}));
                let blocks = summary["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|message| message["content"].as_array().into_iter().flatten())
                    .collect::<Vec<_>>();
                let calls = blocks
                    .iter()
                    .filter(|block| block["type"] == "tool_use")
                    .collect::<Vec<_>>();
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["name"], "read_file");
                assert_eq!(
                    blocks
                        .iter()
                        .filter(|block| block["type"] == "tool_result")
                        .count(),
                    1
                );
            }
            "gemini_generate_content" => {
                let parts = summary["contents"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|content| content["parts"].as_array().into_iter().flatten())
                    .collect::<Vec<_>>();
                let calls = parts
                    .iter()
                    .filter(|part| part.get("functionCall").is_some())
                    .collect::<Vec<_>>();
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["functionCall"]["name"], "read_file");
                assert_eq!(
                    parts
                        .iter()
                        .filter(|part| part.get("functionResponse").is_some())
                        .count(),
                    1
                );
            }
            _ => unreachable!(),
        }

        let mut advertised = summary.clone();
        for key in ["tools", "tool_choice", "parallel_tool_calls"] {
            if let Some(value) = normal.get(key) {
                advertised[key] = value.clone();
            }
        }
        let advertised_bytes = serde_json::to_vec(&advertised).unwrap().len();
        let removed_bytes = advertised_bytes - summary_encoded.body().len();
        let advertised_estimate =
            crate::context_budget::estimate_payload_tokens(&advertised).unwrap();
        let summary_estimate = crate::context_budget::estimate_payload_tokens(&summary).unwrap();
        let budget_consumer = adapter.context_budget_consumer(None, None).unwrap();
        let normal_budget = budget_consumer.assess(normal_context).unwrap();
        let info = normal_budget.request_estimate().unwrap();
        assert_eq!(info.request_bytes, normal_encoded.body().len(), "{label}");
        let sample = codepursuit_core::ContextInputSample {
            prefix: info.prefix.clone().unwrap(),
            request_bytes: info.request_bytes,
            local_tokens: info.local_tokens,
            input_tokens: 1234,
        };
        let same = budget_consumer
            .assess_with_sample(normal_context, Some(&sample))
            .unwrap();
        assert_eq!(same.estimated_tokens(), 1234, "{label}");
        let summary_budget = budget_consumer
            .assess_with_sample(summary_context, Some(&sample))
            .unwrap();
        let info = summary_budget.request_estimate().unwrap();
        assert_eq!(info.request_bytes, summary_encoded.body().len(), "{label}");
        assert!(
            info.prefix.is_none() && info.measured_prefix_tokens.is_none(),
            "{label}"
        );
        assert_eq!(
            summary_budget.estimated_tokens(),
            summary_estimate,
            "{label}: budget assessment must use the encoded Summary shape"
        );
        println!(
            "summary tool advertisement {label}: encoded_bytes_removed={removed_bytes}, heuristic_estimate_delta={}",
            advertised_estimate - summary_estimate,
        );
    }
}

#[test]
fn native_adapters_rewrite_undeclared_unsafe_history_names_without_redeclaring_them() {
    let tools = vec![named_tool_definition("workspace.read")];
    let request = request_with_operation("mcp.demo.search");

    let chat = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap()
    .tools(tools.clone());
    let chat_body = json_body_for(&chat, &request);
    assert_eq!(chat_body["tools"].as_array().unwrap().len(), 1);
    let chat_history_names = chat_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flatten()
        .map(|call| call["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(chat_history_names.len(), 2);
    for name in &chat_history_names {
        assert_wire_safe_tool_name(name, "mcp.demo.search");
    }
    assert_eq!(chat_history_names[0], chat_history_names[1]);

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages"))
        .unwrap()
        .tools(tools.clone());
    let anthropic_body = json_body_for(&anthropic, &request);
    assert_eq!(anthropic_body["tools"].as_array().unwrap().len(), 1);
    let anthropic_history_names = anthropic_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap().iter())
        .filter(|block| block["type"].as_str() == Some("tool_use"))
        .map(|block| block["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(anthropic_history_names.len(), 2);
    for name in &anthropic_history_names {
        assert_wire_safe_tool_name(name, "mcp.demo.search");
    }
    assert!(
        anthropic_history_names
            .iter()
            .all(|name| *name == anthropic_history_names[0])
    );

    let gemini = GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
        .unwrap()
        .tools(tools);
    let gemini_body = json_body_for(&gemini, &request);
    assert_eq!(
        gemini_body["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let gemini_history_names = gemini_body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap().iter())
        .filter_map(|part| {
            part.get("functionCall")
                .or_else(|| part.get("functionResponse"))
                .map(|call| call["name"].as_str().unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(gemini_history_names.len(), 4);
    for name in &gemini_history_names {
        assert_wire_safe_tool_name(name, "mcp.demo.search");
    }
    assert!(
        gemini_history_names
            .iter()
            .all(|name| *name == gemini_history_names[0])
    );
}

#[test]
fn after_edit_hook_diagnostics_encode_as_user_notices_without_model_toolcalls() {
    let call = ToolCallId::new("after-edit-hook-call").unwrap();
    let attempt = ModelAttemptId::new("after-edit-hook-attempt").unwrap();
    let turn = TurnId::new("after-edit-hook-turn").unwrap();
    let effect = EffectId::new("after-edit-hook-effect").unwrap();
    let operation = "hook.after_edit.v1";
    let arguments = r#"{"schema_version":1,"event":"after_edit","changed_paths":["src/lib.rs"]}"#;
    let intent = ToolIntent::new(
        call.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Hook,
            "cargo-check",
            WorkspaceId::new("after-edit-hook-workspace").unwrap(),
        )
        .unwrap(),
        operation,
        arguments,
        vec!["workspace:read-only".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            effect.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: turn.clone(),
                    source: codepursuit_core::TurnInputSource::User,
                    input: "change the source".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: call.clone(),
                    proposal: ToolProposal::new(call.clone(), operation, arguments).unwrap(),
                    intent: intent.clone(),
                },
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id: turn.clone(),
                    attempt_id: attempt.clone(),
                    tool_call_id: call,
                    intent_digest: intent.digest().clone(),
                    outcome: CanonicalToolOutcome::Effect(codepursuit_protocol::EffectToolOutcome {
                        effect_id: effect,
                        outcome: EffectOutcome::Failed,
                        result: Some(
                            ToolResult::json(
                                r#"{"schema_version":1,"status":"fail","exit_code":1,"stdout":"compiled src/lib.rs","stderr":"error: missing semicolon"}"#,
                                ToolResultSensitivity::Workspace,
                                ToolResultInjectionBoundary::UntrustedExternal,
                            )
                            .unwrap(),
                        ),
                    }),
                },
            ],
        )
        .unwrap();
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("after-edit-hook-request").unwrap(),
        context,
    };
    let adapters: Vec<Box<dyn NativeProviderAdapter>> = vec![
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
        Box::new(
            ChatCompletionsAdapter::new(
                target("zai", "chat_completions"),
                ChatCompletionsDialect::ZaiGlm,
            )
            .unwrap(),
        ),
        Box::new(
            ChatCompletionsAdapter::new(
                target("kimi", "chat_completions"),
                ChatCompletionsDialect::Kimi,
            )
            .unwrap(),
        ),
        Box::new(
            ChatCompletionsAdapter::new(
                target("custom", "chat_completions"),
                ChatCompletionsDialect::Custom,
            )
            .unwrap(),
        ),
    ];
    for adapter in adapters {
        let body = json_body_for(adapter.as_ref(), &request);
        let encoded = body.to_string();
        assert!(encoded.contains("cargo-check"), "{encoded}");
        assert!(encoded.contains("exit_code"), "{encoded}");
        assert!(encoded.contains("missing semicolon"), "{encoded}");
        for field in [
            "function_call",
            "function_call_output",
            "tool_calls",
            "tool_use",
            "tool_result",
            "functionCall",
            "functionResponse",
        ] {
            assert!(
                !encoded.contains(field),
                "local Hook must not use {field}: {encoded}"
            );
        }
    }
}

#[test]
fn native_adapters_encode_the_latest_tool_directory() {
    let mut adapters: Vec<Box<dyn NativeProviderAdapter>> = vec![
        Box::new(
            OpenAiResponsesAdapter::new(target("openai", "responses"))
                .unwrap()
                .tools(vec![named_tool_definition("build_write")]),
        ),
        Box::new(
            AnthropicMessagesAdapter::new(target("anthropic", "messages"))
                .unwrap()
                .tools(vec![named_tool_definition("build_write")]),
        ),
        Box::new(
            GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
                .unwrap()
                .tools(vec![named_tool_definition("build_write")]),
        ),
        Box::new(
            ChatCompletionsAdapter::new(
                target("custom", "chat_completions"),
                ChatCompletionsDialect::Custom,
            )
            .unwrap()
            .tools(vec![named_tool_definition("build_write")]),
        ),
    ];

    for mut adapter in adapters.drain(..) {
        adapter
            .set_tool_directory(vec![named_tool_definition("plan_read")])
            .unwrap();
        let body = adapter.encode_request(&request(), None).unwrap();
        let body = String::from_utf8_lossy(body.body());
        assert!(body.contains("plan_read"), "{body}");
        assert!(!body.contains("build_write"), "{body}");
    }
}

#[test]
fn all_seven_adapters_encode_the_same_canonical_context() {
    let tool = tool_definition();
    let adapters: Vec<(&str, Box<dyn NativeProviderAdapter>)> = vec![
        (
            "openai",
            Box::new(
                OpenAiResponsesAdapter::new(target("openai", "responses"))
                    .unwrap()
                    .tools(vec![tool.clone()]),
            ),
        ),
        (
            "anthropic",
            Box::new(
                AnthropicMessagesAdapter::new(target("anthropic", "messages"))
                    .unwrap()
                    .tools(vec![tool.clone()]),
            ),
        ),
        (
            "gemini",
            Box::new(
                GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
                    .unwrap()
                    .tools(vec![tool.clone()]),
            ),
        ),
        (
            "deepseek",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("deepseek", "chat_completions"),
                    ChatCompletionsDialect::DeepSeek,
                )
                .unwrap()
                .tools(vec![tool.clone()]),
            ),
        ),
        (
            "zai",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("zai", "chat_completions"),
                    ChatCompletionsDialect::ZaiGlm,
                )
                .unwrap()
                .tools(vec![tool.clone()]),
            ),
        ),
        (
            "kimi",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("kimi", "chat_completions"),
                    ChatCompletionsDialect::Kimi,
                )
                .unwrap()
                .tools(vec![tool.clone()]),
            ),
        ),
        (
            "custom",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("custom", "chat_completions"),
                    ChatCompletionsDialect::Custom,
                )
                .unwrap()
                .tools(vec![tool]),
            ),
        ),
    ];

    for (name, adapter) in &adapters {
        let body = json_body(adapter.as_ref());
        let encoded = body.to_string();
        assert!(encoded.contains("first user message"), "{name}");
        assert!(encoded.contains("visible assistant reply"), "{name}");
        assert!(encoded.contains("read_file"), "{name}");
        assert!(encoded.contains("AuthorizationDenied"), "{name}");
        let configured = adapter
            .encode_request(&request(), std::num::NonZeroU32::new(48_000))
            .unwrap();
        let configured: Value = serde_json::from_slice(configured.body()).unwrap();
        let output_path = match *name {
            "openai" => "/max_output_tokens",
            "gemini" => "/generationConfig/maxOutputTokens",
            _ => "/max_tokens",
        };
        assert_eq!(
            configured.pointer(output_path),
            Some(&json!(48_000)),
            "{name}"
        );
    }

    let openai = json_body(adapters[0].1.as_ref());
    assert!(openai.get("max_output_tokens").is_none());
    assert_eq!(openai["store"], false);
    assert!(openai.get("reasoning").is_none());

    let gemini = json_body(adapters[2].1.as_ref());
    assert!(gemini["generationConfig"].get("maxOutputTokens").is_none());
    assert!(gemini.get("model").is_none());
    assert_eq!(gemini["contents"][1]["parts"].as_array().unwrap().len(), 3);
    assert_eq!(gemini["contents"][2]["parts"].as_array().unwrap().len(), 2);

    let anthropic = json_body(adapters[1].1.as_ref());
    assert_eq!(anthropic["max_tokens"], 32000);
    assert_eq!(
        anthropic["messages"][1]["content"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        anthropic["messages"][2]["content"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let deepseek = json_body(adapters[3].1.as_ref());
    assert_eq!(deepseek["max_tokens"], 32000);
    assert!(deepseek.get("thinking").is_none());
    assert_eq!(deepseek["stream_options"], json!({"include_usage":true}));

    let zai = json_body(adapters[4].1.as_ref());
    assert!(zai.get("thinking").is_none());
    assert!(zai.get("tool_stream").is_none());
    assert!(zai.get("stream_options").is_none());

    let kimi = json_body(adapters[5].1.as_ref());
    assert!(kimi.get("thinking").is_none());
    assert_eq!(kimi["stream_options"], json!({"include_usage":true}));

    let custom = json_body(adapters[6].1.as_ref());
    assert!(custom.get("thinking").is_none());
    assert!(custom.get("stream_options").is_none());
    assert_eq!(custom["messages"][1]["content"], "visible assistant reply");
    assert_eq!(
        custom["messages"][1]["tool_calls"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn all_provider_system_slots_encode_builtin_and_personal_instructions() {
    let tool = tool_definition();
    let adapters: Vec<(&str, Box<dyn NativeProviderAdapter>)> = vec![
        (
            "openai",
            Box::new(
                OpenAiResponsesAdapter::new(target("openai", "responses"))
                    .unwrap()
                    .tools(vec![tool.clone()]),
            ),
        ),
        (
            "anthropic",
            Box::new(
                AnthropicMessagesAdapter::new(target("anthropic", "messages"))
                    .unwrap()
                    .tools(vec![tool.clone()]),
            ),
        ),
        (
            "gemini",
            Box::new(
                GeminiGenerateContentAdapter::new(target("gemini", "generate_content"))
                    .unwrap()
                    .tools(vec![tool.clone()]),
            ),
        ),
        (
            "deepseek",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("deepseek", "chat_completions"),
                    ChatCompletionsDialect::DeepSeek,
                )
                .unwrap()
                .tools(vec![tool.clone()]),
            ),
        ),
        (
            "zai",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("zai", "chat_completions"),
                    ChatCompletionsDialect::ZaiGlm,
                )
                .unwrap()
                .tools(vec![tool.clone()]),
            ),
        ),
        (
            "kimi",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("kimi", "chat_completions"),
                    ChatCompletionsDialect::Kimi,
                )
                .unwrap()
                .tools(vec![tool.clone()]),
            ),
        ),
        (
            "custom",
            Box::new(
                ChatCompletionsAdapter::new(
                    target("custom", "chat_completions"),
                    ChatCompletionsDialect::Custom,
                )
                .unwrap()
                .tools(vec![tool]),
            ),
        ),
    ];
    let request = request_with_agent_instruction();

    for (name, adapter) in &adapters {
        let body = json_body_for(adapter.as_ref(), &request);
        let encoded = body.to_string();
        assert!(encoded.contains("base agent contract"), "{name}");
        match *name {
            "openai" => assert_eq!(
                body["input"][0],
                json!({"role":"developer", "content":"base agent contract"})
            ),
            "anthropic" => assert_eq!(
                body["system"][0],
                json!({"type":"text", "text":"base agent contract"})
            ),
            "gemini" => assert_eq!(
                body["systemInstruction"]["parts"][0],
                json!({"text":"base agent contract"})
            ),
            _ => assert_eq!(
                body["messages"][0],
                json!({"role":"system", "content":"base agent contract"})
            ),
        }
        let personal = "Context source: personal:AGENTS.md\nContext scope: All workspaces (personal baseline)\n\npersonal coding preference";
        match *name {
            "openai" => assert_eq!(
                body["input"][1],
                json!({"role":"developer", "content":personal})
            ),
            "anthropic" => assert_eq!(body["system"][1], json!({"type":"text", "text":personal})),
            "gemini" => assert_eq!(
                body["systemInstruction"]["parts"][1],
                json!({"text":personal})
            ),
            _ => assert_eq!(
                body["messages"][1],
                json!({"role":"system", "content":personal})
            ),
        }
    }
}

#[test]
fn all_native_formats_send_resolved_attachments_as_user_content() {
    let request = request_with_attachments();
    let image_base64 = base64::engine::general_purpose::STANDARD.encode(ATTACHED_IMAGE);

    let openai = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let openai_body = json_body_for(&openai, &request);
    let openai_user = openai_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["role"] == "user")
        .unwrap();
    let openai_content = openai_user["content"].as_array().unwrap();
    assert_eq!(
        openai_content[0],
        json!({
            "type":"input_text",
            "text":"Review the attached source and screenshot.",
        })
    );
    assert_eq!(openai_content[1]["type"], "input_text");
    assert!(
        openai_content[1]["text"]
            .as_str()
            .unwrap()
            .contains("src/answer.rs")
    );
    assert!(
        openai_content[1]["text"]
            .as_str()
            .unwrap()
            .contains("fn answer() -> u32 { 42 }")
    );
    assert_eq!(
        openai_content[2],
        json!({
            "type":"input_text",
            "text":"[Attached image: result.png]",
        })
    );
    assert_eq!(openai_content[3]["type"], "input_image");
    assert_eq!(
        openai_content[3]["image_url"],
        format!("data:image/png;base64,{image_base64}")
    );
    assert!(openai_body.to_string().contains("result.png"));
    assert!(
        !openai_body
            .to_string()
            .contains("/tmp/codepursuit/screenshots")
    );
    assert!(openai_body.get("system").is_none());

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let anthropic_body = json_body_for(&anthropic, &request);
    let anthropic_user = &anthropic_body["messages"][0];
    assert_eq!(anthropic_user["role"], "user");
    let anthropic_content = anthropic_user["content"].as_array().unwrap();
    assert_eq!(
        anthropic_content[0],
        json!({
            "type":"text",
            "text":"Review the attached source and screenshot.",
        })
    );
    assert!(
        anthropic_content[1]["text"]
            .as_str()
            .unwrap()
            .contains("src/answer.rs")
    );
    assert_eq!(
        anthropic_content[2],
        json!({
            "type":"text",
            "text":"[Attached image: result.png]",
        })
    );
    assert_eq!(
        anthropic_content[3],
        json!({
            "type":"image",
            "source":{
                "type":"base64",
                "media_type":"image/png",
                "data":image_base64.clone(),
            },
        })
    );
    assert!(!anthropic_body["system"].to_string().contains("result.png"));
    assert!(
        !anthropic_body
            .to_string()
            .contains("/tmp/codepursuit/screenshots")
    );

    let gemini = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let gemini_body = json_body_for(&gemini, &request);
    let gemini_user = &gemini_body["contents"][0];
    assert_eq!(gemini_user["role"], "user");
    let gemini_parts = gemini_user["parts"].as_array().unwrap();
    assert_eq!(
        gemini_parts[0],
        json!({
            "text":"Review the attached source and screenshot.",
        })
    );
    assert!(
        gemini_parts[1]["text"]
            .as_str()
            .unwrap()
            .contains("src/answer.rs")
    );
    assert_eq!(
        gemini_parts[2],
        json!({
            "text":"[Attached image: result.png]",
        })
    );
    assert_eq!(
        gemini_parts[3],
        json!({
            "inlineData":{
                "mimeType":"image/png",
                "data":image_base64.clone(),
            },
        })
    );
    assert!(
        !gemini_body["systemInstruction"]
            .to_string()
            .contains("result.png")
    );
    assert!(
        !gemini_body
            .to_string()
            .contains("/tmp/codepursuit/screenshots")
    );

    let chat = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap();
    let chat_body = json_body_for(&chat, &request);
    let chat_user = &chat_body["messages"][0];
    assert_eq!(chat_user["role"], "user");
    let chat_content = chat_user["content"].as_array().unwrap();
    assert_eq!(
        chat_content[0],
        json!({
            "type":"text",
            "text":"Review the attached source and screenshot.",
        })
    );
    assert!(
        chat_content[1]["text"]
            .as_str()
            .unwrap()
            .contains("src/answer.rs")
    );
    assert_eq!(
        chat_content[2],
        json!({
            "type":"text",
            "text":"[Attached image: result.png]",
        })
    );
    assert_eq!(
        chat_content[3],
        json!({
            "type":"image_url",
            "image_url":{
                "url":format!("data:image/png;base64,{image_base64}"),
            },
        })
    );
    for (kind, dialect) in [
        ("kimi", ChatCompletionsDialect::Kimi),
        ("zai", ChatCompletionsDialect::ZaiGlm),
    ] {
        let adapter =
            ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect).unwrap();
        let body = json_body_for(&adapter, &request);
        assert_eq!(body["messages"][0]["role"], "user", "{kind}");
        assert_eq!(body["messages"][0]["content"][3], chat_content[3], "{kind}");
    }
    assert_eq!(chat_body["messages"][0]["role"], "user");
    assert!(!chat_body["messages"][0].to_string().contains("system"));
    assert!(
        !chat_body
            .to_string()
            .contains("/tmp/codepursuit/screenshots")
    );
}

#[test]
fn native_tool_result_images_keep_their_tool_identity_and_chat_rejects_them_locally() {
    let request = request_with_tool_image("workspace.read", None);
    let base64 = base64::engine::general_purpose::STANDARD.encode(ATTACHED_IMAGE);

    let openai = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let body = json_body_for(&openai, &request);
    let output = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["call_id"], "call-tool-image");
    assert_eq!(output["output"][1]["type"], "input_text");
    assert!(
        output["output"][1]["text"]
            .as_str()
            .unwrap()
            .contains("preview image")
    );
    assert_eq!(output["output"][2]["type"], "input_image");
    assert_eq!(
        output["output"][2]["image_url"],
        format!("data:image/png;base64,{base64}")
    );
    assert_eq!(
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "user")
            .count(),
        1
    );
    assert!(!body.to_string().contains("screenshot.png"));

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let body = json_body_for(&anthropic, &request);
    let result = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .find(|block| block["type"] == "tool_result")
        .unwrap();
    assert_eq!(result["tool_use_id"], "call-tool-image");
    assert!(result["content"].as_array().unwrap().iter().any(|block| {
        block["type"] == "image"
            && block["source"]["media_type"] == "image/png"
            && block["source"]["data"] == base64
    }));

    let gemini = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let body = json_body_for(&gemini, &request);
    let response = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|content| content["parts"].as_array().unwrap())
        .find_map(|part| part.get("functionResponse"))
        .unwrap();
    assert_eq!(response["id"], "call-tool-image");
    assert_eq!(response["parts"][0]["inlineData"]["mimeType"], "image/png");
    assert_eq!(response["parts"][0]["inlineData"]["data"], base64);

    let chat = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap();
    assert_eq!(
        chat.encode_request(&request, None).unwrap_err().detail(),
        "Chat Completions tool messages cannot carry images"
    );
}

#[test]
fn responses_budget_reuses_only_an_unchanged_measured_image_prefix() {
    use codepursuit_core::{
        ContextError, ContextInputSample, ContextLimitSource, ModelContextLimits,
    };

    let adapter = OpenAiResponsesAdapter::new(
        target("deepseek", "responses")
            .with_model(ProviderModelIdentity::new("deepseek-flash").unwrap()),
    )
    .unwrap();
    let limits = ModelContextLimits::new(
        Some(32_768),
        None,
        None,
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let consumer = adapter
        .context_budget_consumer(std::num::NonZeroU32::new(2048), Some(limits))
        .unwrap();
    let mut compiler = ContextCompiler::default()
        .with_attachment_reader(std::sync::Arc::new(AttachmentFixtureReader))
        .with_budget_consumer(consumer);
    let message = |id: &str, input: String, image: bool| SemanticLedgerEntry::UserInputAccepted {
        turn_id: TurnId::new(id).unwrap(),
        source: TurnInputSource::User,
        input,
        attachments: image
            .then(|| input_attachment("result.png", "image/png", ATTACHED_IMAGE, 1))
            .into_iter()
            .collect(),
    };
    let mut ledger = vec![message("first", "中".repeat(13_500), true)];
    let epoch = ContextEpoch(0);
    let first = compiler.compile(epoch, &ledger).unwrap();
    let budget = first.budget_assessment().unwrap();
    assert!(budget.images_unestimated());
    let info = budget.request_estimate().unwrap();
    assert_eq!(info.measured_prefix_tokens, None);
    ledger.push(message("second", "文".repeat(500), false));
    assert!(matches!(
        compiler.compile(epoch, &ledger),
        Err(ContextError::TokenBudgetExceeded {
            available: 27_648,
            ..
        })
    ));
    let sample = ContextInputSample {
        prefix: info
            .prefix
            .clone()
            .expect("the service measured the whole image request"),
        request_bytes: info.request_bytes,
        local_tokens: info.local_tokens,
        input_tokens: 14_000,
    };
    compiler.set_input_sample(Some(sample.clone()));
    let next = compiler.compile(epoch, &ledger).unwrap();
    let budget = next.budget_assessment().unwrap();
    let next_info = budget.request_estimate().unwrap();
    assert!(budget.images_unestimated());
    assert_eq!(next_info.measured_prefix_tokens, Some(14_000));
    assert_eq!(
        budget.estimated_tokens(),
        14_000 + next_info.local_tokens - info.local_tokens
    );

    // Reattaching the very same image adds an unmeasured image to the suffix.
    ledger[1] = message("second", "文".repeat(500), true);
    assert!(matches!(
        compiler.compile(epoch, &ledger),
        Err(ContextError::TokenBudgetExceeded {
            available: 27_648,
            ..
        })
    ));
    // A high measured input can also stop a request that would fit locally.
    ledger[1] = message("second", "Check again".to_owned(), false);
    compiler.set_input_sample(None);
    compiler.compile(epoch, &ledger).unwrap();
    compiler.set_input_sample(Some(ContextInputSample {
        input_tokens: 27_648,
        ..sample
    }));
    assert!(matches!(
        compiler.compile(epoch, &ledger),
        Err(ContextError::TokenBudgetExceeded { required, available: 27_648 }) if required > 27_648
    ));
}

#[test]
fn deepseek_responses_preserves_flash_image_when_effort_is_set_and_cleared() {
    let flash = ProviderModelIdentity::new("deepseek-flash").unwrap();
    let mut adapter =
        OpenAiResponsesAdapter::new(target("deepseek", "responses").with_model(flash.clone()))
            .unwrap();
    let request = request_with_attachments();
    adapter
        .select_model(
            flash.clone(),
            Some(NativeReasoningEffort::new("high").unwrap()),
            None,
            None,
        )
        .unwrap();
    let body = json_body_for(&adapter, &request);
    assert_eq!(body["model"], "deepseek-flash");
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(body.get("reasoning_effort").is_none());
    let user = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["role"] == "user")
        .unwrap();
    let png = base64::engine::general_purpose::STANDARD.encode(ATTACHED_IMAGE);
    assert_eq!(
        user["content"][3]["image_url"],
        format!("data:image/png;base64,{png}")
    );

    adapter.select_model(flash, None, None, None).unwrap();
    let reset = json_body_for(&adapter, &request);
    assert!(reset.get("reasoning").is_none());
    assert_eq!(reset["input"], body["input"]);

    adapter
        .select_model(
            ProviderModelIdentity::new("deepseek-v4-pro").unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        adapter.encode_request(&request, None).unwrap_err().detail(),
        "DeepSeek Responses image input requires the deepseek-flash model"
    );
}

#[test]
fn deepseek_responses_uses_explicit_native_surface_safe_names_and_instruction_roles() {
    let mut target = target("deepseek", "responses")
        .with_model(ProviderModelIdentity::new("deepseek-flash").unwrap());
    let request = request_with_tool_image("workspace.read", Some("agent instructions"));
    let tools = vec![
        named_tool_definition("workspace.read"),
        named_tool_definition("workspace_read"),
        named_tool_definition("mcp.browser.open"),
    ];
    let adapter = OpenAiResponsesAdapter::new(target.clone())
        .unwrap()
        .tools(tools);
    let body = json_body_for(&adapter, &request);
    let wire_name = body["tools"][0]["name"].as_str().unwrap();
    assert_wire_safe_tool_name(wire_name, "workspace.read");
    assert_ne!(wire_name, "workspace_read");
    assert_eq!(target.provider_kind().as_str(), "deepseek");
    assert_eq!(body["input"][0]["role"], "system");
    assert_eq!(body["input"][0]["content"], "agent instructions");
    assert_eq!(body["tools"][1]["name"], "workspace_read");
    assert_eq!(body["tools"][2]["name"], "mcp__browser__open");
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["name"], wire_name);
    assert_eq!(
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| { item["type"] == "function_call_output" })
            .unwrap()["call_id"],
        "call-tool-image"
    );
    assert!(body.get("store").is_none());
    assert!(body.get("parallel_tool_calls").is_none());

    target = target.with_model(ProviderModelIdentity::new("deepseek-v4-pro").unwrap());
    let unsupported = OpenAiResponsesAdapter::new(target)
        .unwrap()
        .tools(vec![named_tool_definition("workspace.read")]);
    assert_eq!(
        unsupported
            .encode_request(&request, None)
            .unwrap_err()
            .detail(),
        "DeepSeek Responses image input requires the deepseek-flash model"
    );
}

#[test]
fn deepseek_responses_requires_native_reasoning_and_terminal_proof_and_reverses_names() {
    let request = request_with_tool_image("workspace.read", None);
    let adapter = OpenAiResponsesAdapter::new(
        target("deepseek", "responses")
            .with_model(ProviderModelIdentity::new("deepseek-flash").unwrap()),
    )
    .unwrap()
    .tools(vec![
        named_tool_definition("workspace.read"),
        named_tool_definition("workspace_read"),
    ]);
    let body = json_body_for(&adapter, &request);
    let wire_name = body["tools"][0]["name"].as_str().unwrap();
    let reasoning = "private reasoning";
    let encrypted_metadata = "provider-opaque-metadata";
    let call_id = "deepseek-responses-call";
    let full_output = json!([
        {"id":"reason-1","type":"reasoning","status":"completed","content":[{"type":"reasoning_text","text":reasoning}],"encrypted_content":encrypted_metadata},
        {"id":"function-1","type":"function_call","call_id":call_id,"name":wire_name,"arguments":"{}","status":"completed"}
    ]);
    let mut frames = vec![
        json!({"type":"response.created","response":{"id":"ds-response","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"reason-1","type":"reasoning","content":[],"encrypted_content":encrypted_metadata}}),
        json!({"type":"response.content_part.added","item_id":"reason-1","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":""}}),
        json!({"type":"response.reasoning_text.delta","item_id":"reason-1","output_index":0,"content_index":0,"delta":reasoning}),
        json!({"type":"response.reasoning_text.done","item_id":"reason-1","output_index":0,"content_index":0,"text":reasoning}),
        json!({"type":"response.content_part.done","item_id":"reason-1","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":reasoning}}),
        json!({"type":"response.output_item.done","output_index":0,"item":full_output[0]}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"function-1","type":"function_call","call_id":call_id,"name":wire_name,"arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"function-1","output_index":1,"delta":"{}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"function-1","output_index":1,"arguments":"{}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":full_output[1]}),
        json!({"type":"response.completed","response":{"id":"ds-response","object":"response","status":"completed","output":full_output,"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}}),
    ];
    for (sequence, frame) in frames.iter_mut().enumerate() {
        frame["sequence_number"] = json!(sequence);
    }
    let encode_stream = |frames: &[Value]| {
        frames
            .iter()
            .map(|frame| {
                format!(
                    "event: {}\ndata: {}\n\n",
                    frame["type"].as_str().unwrap(),
                    frame
                )
            })
            .collect::<String>()
    };
    let stream = encode_stream(&frames);
    let attempt = ModelAttemptId::new("attempt-tool-image-request").unwrap();
    // A raw canonical MCP name is not its advertised DeepSeek alias. Accepting
    // it would commit native history that cannot be replayed on the next call.
    for invalid_name in ["   ", "mcp.alpha.search"] {
        let raw = stream.replace(wire_name, invalid_name);
        let invalid = adapter.normalize_for_request(
            &request,
            &attempt,
            &[raw.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert!(!invalid.iter().any(|event| matches!(
            event,
            ProviderEvent::AssistantProposalAccepted { .. }
                | ProviderEvent::AssistantContinuation { .. }
                | ProviderEvent::ToolCallStarted { .. }
        )));
        assert!(
            invalid
                .iter()
                .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
        );
    }
    let events = adapter.normalize_for_request(
        &request,
        &attempt,
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallStarted { name, tool_call_id: observed, .. }
            if name == "workspace.read" && observed.as_str() == call_id
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. }
            if tool_call_ids.iter().any(|id| id.as_str() == call_id)
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
    )));

    let (assistant_item_id, continuation) = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantContinuation {
                assistant_item_id,
                continuation,
                ..
            } => Some((assistant_item_id.clone(), continuation.clone())),
            _ => None,
        })
        .unwrap();
    let follow_up_turn = TurnId::new("deepseek-follow-up-turn").unwrap();
    let follow_up_intent = ToolIntent::new(
        ToolCallId::new(call_id).unwrap(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "deepseek-follow-up",
            WorkspaceId::new("deepseek-follow-up-workspace").unwrap(),
        )
        .unwrap(),
        "workspace.read",
        "{}",
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("deepseek-follow-up-effect").unwrap(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let call_proposal = ToolProposal::new(
        follow_up_intent.tool_call_id().clone(),
        "workspace.read",
        "{}",
    )
    .unwrap();
    let replay_context = ContextCompiler::default()
        .compile(
            ContextEpoch(1),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: follow_up_turn.clone(),
                    source: TurnInputSource::User,
                    input: "continue".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: follow_up_turn.clone(),
                    attempt_id: attempt.clone(),
                    assistant_item_id,
                    text: String::new(),
                    continuation: Some(continuation),
                },
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: follow_up_turn,
                    attempt_id: attempt.clone(),
                    tool_call_id: follow_up_intent.tool_call_id().clone(),
                    proposal: call_proposal,
                    intent: follow_up_intent,
                },
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id: TurnId::new("deepseek-follow-up-turn").unwrap(),
                    attempt_id: attempt.clone(),
                    tool_call_id: ToolCallId::new(call_id).unwrap(),
                    intent_digest: codepursuit_core::IntentDigest::new("deepseek-follow-up-intent")
                        .unwrap(),
                    outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                        reason: ToolNotExecutedReason::AuthorizationDenied,
                    }),
                },
            ],
        )
        .unwrap();
    let replay_request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("deepseek-follow-up-attempt").unwrap(),
        context: replay_context,
    };
    let replay: Value = serde_json::from_slice(
        adapter
            .encode_request(&replay_request, None)
            .unwrap()
            .body(),
    )
    .unwrap();
    let reasoning_item = replay["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "reasoning")
        .unwrap();
    assert_eq!(reasoning_item["content"][0]["text"], reasoning);
    assert!(reasoning_item.get("summary").is_none());
    assert!(reasoning_item.get("encrypted_content").is_none());
    assert_eq!(
        replay["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap()["name"],
        wire_name
    );

    let mut mismatched_frames = frames.clone();
    mismatched_frames[6]["item"]["encrypted_content"] = json!("different-provider-opaque-metadata");
    let mismatched_events = adapter.normalize_for_request(
        &request,
        &attempt,
        &[encode_stream(&mismatched_frames).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(
        !mismatched_events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
    );
    assert!(mismatched_events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Failed
    )));

    let mut malformed_frames = frames;
    malformed_frames[1]["item"]["encrypted_content"] = json!({"not":"a string"});
    let malformed_events = adapter.normalize_for_request(
        &request,
        &attempt,
        &[encode_stream(&malformed_frames).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(
        !malformed_events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
    );
    assert!(malformed_events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Failed
    )));
}

#[test]
fn mcp_wire_identity_survives_catalog_changes_and_plan_revocation() {
    use crate::request::ProviderToolNameMap;

    let directory = |tools: &[&str]| {
        tools
            .iter()
            .copied()
            .map(named_tool_definition)
            .collect::<Vec<_>>()
    };
    for (original, shadow, selected) in [
        (
            "mcp.alpha.search.with_filters",
            "mcp.alpha.search_with_filters",
            "mcp.beta.search.with_filters",
        ),
        ("mcp.result.read", "mcp_result.read", "mcp.beta.read"),
    ] {
        let history = request_with_operation(original);
        let initial = ProviderToolNameMap::new(&directory(&[original])).unwrap();
        let wire = initial.wire_name(original);
        for catalog in [
            vec![shadow, original, selected],
            vec![original, selected, shadow],
            vec![selected, shadow],
            vec![selected],
            vec![wire],
            vec![],
        ] {
            let tools = directory(&catalog);
            let replay = ProviderToolNameMap::for_request(&tools, &history).unwrap();
            assert_eq!(replay.wire_name(original), wire, "{catalog:?}");
            assert_eq!(replay.canonical_name(wire), original);
            let current = ProviderToolNameMap::new(&tools).unwrap();
            if !catalog.contains(&original) {
                assert!(
                    !current
                        .canonical_to_wire()
                        .values()
                        .any(|name| name == wire)
                );
            }
            for name in catalog {
                let alone = ProviderToolNameMap::new(&directory(&[name])).unwrap();
                assert_eq!(current.wire_name(name), alone.wire_name(name));
                assert_eq!(replay.canonical_name(current.wire_name(name)), name);
            }
        }
    }
}

#[test]
fn deepseek_replays_rejected_undeclared_wire_names_without_a_prior_catalog() {
    let target = target("deepseek", "responses");
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    let turn = TurnId::new("plan-turn").unwrap();
    let attempt = ModelAttemptId::new("stale-attempt").unwrap();
    let item = AssistantItemId::new("stale-message").unwrap();
    let call = ToolCallId::new("stale-call").unwrap();
    let long_tool = named_tool_definition(
        "mcp.alpha.search_the_project_documentation_with_a_very_long_function_name",
    );
    let old_map =
        crate::request::ProviderToolNameMap::new(std::slice::from_ref(&long_tool)).unwrap();
    for wire in ["mcp__alpha__search", old_map.wire_name(long_tool.name())] {
        let native = encode_openai_continuation(
            attempt.as_str(),
            &item,
            vec![json!({
                "id":"stale-function", "type":"function_call", "name":wire,
                "call_id":call.as_str(), "arguments":"{}", "status":"completed"
            })],
        )
        .unwrap();
        let ledger = [
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
                text: String::new(),
                continuation: Some(bound_history(target.clone(), native)),
            },
            SemanticLedgerEntry::ToolProposalRejected {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                proposal: ToolProposal::new(call.clone(), wire, "{}").unwrap(),
                message: "unknown tool".to_owned(),
            },
        ];
        let request = ProviderRequest::Continue {
            attempt_id: ModelAttemptId::new("plan-follow-up").unwrap(),
            context: ContextCompiler::default()
                .compile(ContextEpoch(1), &ledger)
                .unwrap(),
        };
        let body = json_body_for(&adapter, &request);
        assert_eq!(body["input"][0]["name"], wire);
        assert_eq!(body["input"][1]["call_id"], call.as_str());
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert!(body.get("tools").is_none());
    }
}

#[test]
fn deepseek_native_mcp_call_and_result_keep_original_service_when_reordered_or_removed() {
    let target = target("deepseek", "responses");
    let adapter = |catalog: &[&str]| {
        OpenAiResponsesAdapter::new(target.clone())
            .unwrap()
            .tools(catalog.iter().copied().map(named_tool_definition).collect())
    };
    let function = "search_the_project_documentation_with_a_very_long_function_name";
    let original = format!("mcp.alpha.{function}");
    let selected = format!("mcp.beta.{function}");
    let initial = json_body(&adapter(&[&original, &selected]));
    let wire = initial["tools"][0]["name"].as_str().unwrap();
    assert_wire_safe_tool_name(wire, &original);
    let attempt = ModelAttemptId::new("alpha-attempt").unwrap();
    let item = AssistantItemId::new("alpha-message").unwrap();
    let turn = TurnId::new("alpha-turn").unwrap();
    let call = ToolCallId::new("alpha-call").unwrap();
    let effect = EffectId::new("alpha-effect").unwrap();
    let intent = ToolIntent::new(
        call.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Mcp,
            "alpha",
            WorkspaceId::new("workspace").unwrap(),
        )
        .unwrap(),
        "mcp.tools/call",
        json!({"name":function, "arguments":{}}).to_string(),
        vec![format!("mcp:alpha:{original}")],
        Vec::new(),
        vec![PlannedEffect::new(
            effect.clone(),
            EffectRecovery::SafeRetry,
        )],
    )
    .unwrap();
    let make_request = |native_name: &str, native_id: &str, arguments: &str| {
        let continuation = encode_openai_continuation(
            attempt.as_str(),
            &item,
            vec![
                json!({"id":"alpha-function","type":"function_call","name":native_name,
                "call_id":native_id,"arguments":arguments,"status":"completed"}),
            ],
        )
        .unwrap();
        let ledger = [
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
                text: String::new(),
                continuation: Some(bound_history(target.clone(), continuation)),
            },
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                proposal: ToolProposal::new(call.clone(), &original, "{}").unwrap(),
                intent: intent.clone(),
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                tool_call_id: call.clone(),
                intent_digest: intent.digest().clone(),
                outcome: CanonicalToolOutcome::Effect(codepursuit_protocol::EffectToolOutcome {
                    effect_id: effect.clone(),
                    outcome: EffectOutcome::Applied,
                    result: Some(
                        ToolResult::text(
                            "result from alpha",
                            ToolResultSensitivity::Workspace,
                            ToolResultInjectionBoundary::ToolOutput,
                        )
                        .unwrap(),
                    ),
                }),
            },
        ];
        ProviderRequest::Continue {
            attempt_id: ModelAttemptId::new("plan-follow-up").unwrap(),
            context: ContextCompiler::default()
                .compile(ContextEpoch(1), &ledger)
                .unwrap(),
        }
    };
    let request = make_request(wire, call.as_str(), "{}");
    for catalog in [
        vec![&selected[..], &original[..]],
        vec!["workspace.read", &selected, &original],
        vec![&selected],
        vec![],
    ] {
        let body = json_body_for(&adapter(&catalog), &request);
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["input"][0]["name"], wire);
        assert_eq!(body["input"][0]["call_id"], call.as_str());
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["call_id"], call.as_str());
        assert!(
            body["input"][1]["output"]
                .as_str()
                .unwrap()
                .contains("result from alpha")
        );
        assert_eq!(body["tools"].as_array().map_or(0, Vec::len), catalog.len());
        for (i, name) in catalog.iter().enumerate() {
            assert_eq!(body["tools"][i]["name"] == wire, *name == original);
        }
    }
    let plan = adapter(&[&selected]);
    let other_wire = initial["tools"][1]["name"].as_str().unwrap();
    for invalid in [
        make_request(other_wire, call.as_str(), "{}"),
        make_request(wire, "other-call", "{}"),
        make_request(wire, call.as_str(), r#"{"changed":true}"#),
    ] {
        assert!(plan.encode_request(&invalid, None).is_err());
    }
}
