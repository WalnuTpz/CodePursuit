use codepursuit_core::{
    AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderEvent,
    ProviderFailureClass, ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTerminal,
    ProviderTerminalCause, ProviderTransportOptionsFingerprint,
};
use codepursuit_protocol::ModelAttemptId;
use codepursuit_providers::{
    ChatCompletionsAdapter, ChatCompletionsDialect, NativeProviderAdapter, NativeTransportEnd,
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

fn chat_stream(values: impl IntoIterator<Item = Value>, done: bool) -> String {
    let mut stream = values
        .into_iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect::<String>();
    if done {
        stream.push_str("data: [DONE]\n\n");
    }
    stream
}

fn split_inside(value: &str, needle: &str) -> Vec<Vec<u8>> {
    let split = value.find(needle).unwrap() + 1;
    vec![
        value.as_bytes()[..split].to_vec(),
        value.as_bytes()[split..].to_vec(),
    ]
}

fn terminal(events: &[ProviderEvent]) -> &ProviderTerminal {
    events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::Terminal { terminal, .. } => Some(terminal),
            _ => None,
        })
        .unwrap()
}

fn has_acceptance(events: &[ProviderEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
}

#[test]
fn deepseek_accepts_thinking_tool_calls_without_exposing_reasoning() {
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap();
    let stream = chat_stream(
        [
            json!({"id":"thinking-tool","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"reasoning_content":"private-tool-reasoning"},"finish_reason":null}]}),
            json!({"id":"thinking-tool","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"read-1","type":"function","function":{"name":"read_file","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
        ],
        true,
    );
    let events = adapter.normalize(
        &ModelAttemptId::new("thinking-tool-attempt").unwrap(),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(has_acceptance(&events));
    assert!(!format!("{events:?}").contains("private-tool-reasoning"));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantTextDelta { .. } | ProviderEvent::PublicReasoningDelta { .. }
    )));
}

#[test]
fn kimi_and_zai_accept_plaintext_reasoning_with_tool_calls_and_usage() {
    for (kind, dialect) in [
        ("kimi", ChatCompletionsDialect::Kimi),
        ("zai", ChatCompletionsDialect::ZaiGlm),
    ] {
        let adapter =
            ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect).unwrap();
        let stream = chat_stream(
            [
                json!({"id":"native-chat","model":format!("{kind}-fixture-model-v1"),"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":""},"finish_reason":null}]}),
                json!({"id":"native-chat","model":format!("{kind}-fixture-model-v1"),"choices":[{"index":0,"delta":{"reasoning_content":"private-","content":"visible"},"finish_reason":null}]}),
                json!({"id":"native-chat","model":format!("{kind}-fixture-model-v1"),"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"native-call","type":"function","function":{"name":"read_file","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
                json!({"id":"native-chat","model":format!("{kind}-fixture-model-v1"),"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7}}),
            ],
            true,
        );
        let events = adapter.normalize(
            &ModelAttemptId::new(format!("{kind}-native-attempt")).unwrap(),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Completed
        );
        assert!(has_acceptance(&events));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::AssistantContinuation { continuation, .. }
                if continuation.as_str() == "private-"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::UsageObserved { usage, .. }
                if usage.total_tokens() == Some(7)
        )));
    }
}

#[test]
fn chat_reasoning_fields_are_strict_and_custom_uses_reasoning_continuation() {
    for (kind, dialect) in [
        ("kimi", ChatCompletionsDialect::Kimi),
        ("zai", ChatCompletionsDialect::ZaiGlm),
        ("custom", ChatCompletionsDialect::Custom),
    ] {
        let adapter =
            ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect).unwrap();
        let stream = chat_stream(
            [json!({
                "id":"malformed-reasoning",
                "model":format!("{kind}-fixture-model-v1"),
                "choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":17},"finish_reason":"stop"}],
            })],
            true,
        );
        let events = adapter.normalize(
            &ModelAttemptId::new(format!("{kind}-malformed-reasoning")).unwrap(),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
        assert!(!has_acceptance(&events));
    }

    let adapter = ChatCompletionsAdapter::new(
        target("custom", "chat_completions"),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();

    let text_stream = chat_stream(
        [
            json!({"id":"custom-text","model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","reasoning":"private-text-analysis-","content":"visible-"},"finish_reason":null}]}),
            json!({"id":"custom-text","model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"reasoning":"canary","content":"reply"},"finish_reason":"stop"}]}),
        ],
        true,
    );
    let text_events = adapter.normalize(
        &ModelAttemptId::new("custom-text-attempt").unwrap(),
        &split_inside(&text_stream, "visible-"),
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&text_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(text_events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantContinuation { continuation, .. }
            if continuation.as_str() == "private-text-analysis-canary"
    )));
    let visible_text = text_events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(visible_text, "visible-reply");
    assert!(
        !text_events
            .iter()
            .any(|event| matches!(event, ProviderEvent::PublicReasoningDelta { .. }))
    );
    assert!(!format!("{text_events:?}").contains("private-text-analysis"));

    let tool_stream = chat_stream(
        [
            json!({"id":"custom-tool","model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","reasoning":"private-tool-"},"finish_reason":null}]}),
            json!({"id":"custom-tool","model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"reasoning":"analysis-canary","tool_calls":[{"index":0,"id":"custom-call","type":"function","function":{"name":"read_file","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
        ],
        true,
    );
    let tool_events = adapter.normalize(
        &ModelAttemptId::new("custom-tool-attempt").unwrap(),
        &[tool_stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&tool_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(has_acceptance(&tool_events));
    assert!(tool_events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantContinuation { continuation, .. }
            if continuation.as_str() == "private-tool-analysis-canary"
    )));
    assert!(!format!("{tool_events:?}").contains("private-tool-analysis"));

    let unsupported_stream = chat_stream(
        [json!({
            "id":"custom-unsupported-reasoning-content",
            "model":"custom-fixture-model-v1",
            "choices":[{"index":0,"delta":{"content":"visible","reasoning_content":"unsupported-alias-canary"},"finish_reason":"stop"}],
        })],
        true,
    );
    let unsupported_events = adapter.normalize(
        &ModelAttemptId::new("custom-unsupported-reasoning-content-attempt").unwrap(),
        &[unsupported_stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&unsupported_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&unsupported_events));

    let conflicting_stream = chat_stream(
        [json!({
            "id":"custom-conflicting-reasoning-fields",
            "model":"custom-fixture-model-v1",
            "choices":[{"index":0,"delta":{"content":"visible","reasoning":"supported-canary","reasoning_content":"unsupported-alias-canary"},"finish_reason":"stop"}],
        })],
        true,
    );
    let conflicting_events = adapter.normalize(
        &ModelAttemptId::new("custom-conflicting-reasoning-fields-attempt").unwrap(),
        &[conflicting_stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&conflicting_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&conflicting_events));

    let empty_reasoning_stream = chat_stream(
        [json!({
            "id":"custom-empty-reasoning",
            "model":"custom-fixture-model-v1",
            "choices":[{"index":0,"delta":{"content":"visible","reasoning":""},"finish_reason":"stop"}],
        })],
        true,
    );
    let empty_reasoning_events = adapter.normalize(
        &ModelAttemptId::new("custom-empty-reasoning-attempt").unwrap(),
        &[empty_reasoning_stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&empty_reasoning_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(empty_reasoning_events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantContinuation { continuation, .. } if continuation.as_str().is_empty()
    )));

    let empty_alias_stream = chat_stream(
        [
            json!({"id":"custom-empty-alias","model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","content":"visible","reasoning_content":""},"finish_reason":null}]}),
            json!({"id":"custom-empty-alias","model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"reasoning_content":null},"finish_reason":"stop"}]}),
        ],
        true,
    );
    let empty_alias_events = adapter.normalize(
        &ModelAttemptId::new("custom-empty-alias-attempt").unwrap(),
        &[empty_alias_stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&empty_alias_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(
        !empty_alias_events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
}

#[test]
fn shared_chat_parser_handles_unicode_usage_and_hides_reasoning() {
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap();
    let stream = chat_stream(
        [
            json!({"id":"chat-text","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"hidden-reasoning-canary","content":"A🧶"},"finish_reason":null}]}),
            json!({"id":"chat-text","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"content":"B"},"finish_reason":"stop"}]}),
            json!({"id":"chat-text","model":"deepseek-fixture-model-v1","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"prompt_cache_hit_tokens":2}}),
        ],
        true,
    );
    let events = adapter.normalize(
        &ModelAttemptId::new("attempt-text").unwrap(),
        &split_inside(&stream, "🧶"),
        NativeTransportEnd::CleanEof,
    );

    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                _ => None,
            })
            .collect::<String>(),
        "A🧶B"
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(has_acceptance(&events));
    assert!(!format!("{events:?}").contains("hidden-reasoning-canary"));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::UsageObserved { usage, .. }
            if usage.total_tokens() == Some(5) && usage.cached_input_tokens() == Some(2)
    )));
}

fn tool_stream(valid_arguments: bool, done: bool) -> String {
    let last = if valid_arguments { "txt\"}" } else { "txt\"" };
    chat_stream(
        [
            json!({"id":"chat-tools","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":1,"id":"call-b","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"B."}}]},"finish_reason":null}]}),
            json!({"id":"chat-tools","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-a","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"A."}}]},"finish_reason":null}]}),
            json!({"id":"chat-tools","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":last}},{"index":0,"function":{"arguments":last}}]},"finish_reason":null}]}),
            json!({"id":"chat-tools","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        done,
    )
}

#[test]
fn coding_tool_arguments_are_not_cut_off_by_per_token_sse_overhead() {
    let adapter = ChatCompletionsAdapter::new(
        target("deepseek", "chat_completions"),
        ChatCompletionsDialect::DeepSeek,
    )
    .unwrap();
    let arguments = json!({"path":"calculator.py","content":"x".repeat(16 * 1024)}).to_string();
    let mut frames = vec![
        json!({"id":"coding","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"write","type":"function","function":{"name":"write_file","arguments":""}}]},"finish_reason":null}]}),
    ];
    frames.extend(arguments.as_bytes().chunks(2).map(|fragment| {
        json!({"id":"coding","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":std::str::from_utf8(fragment).unwrap()}}]},"finish_reason":null}]})
    }));
    frames.push(json!({"id":"coding","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}));
    let stream = chat_stream(frames, true);
    assert!(
        stream.len() > 1024 * 1024,
        "framing dwarfs this ordinary source file"
    );
    let events = adapter.normalize(
        &ModelAttemptId::new("coding-attempt").unwrap(),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(events.iter().any(|event| matches!(event,
        ProviderEvent::ToolCallFinalized { arguments: actual, .. } if actual.as_str() == arguments
    )));
}

#[test]
fn shared_chat_parser_accepts_only_complete_valid_tool_proposals() {
    let adapter = ChatCompletionsAdapter::new(
        target("kimi", "chat_completions"),
        ChatCompletionsDialect::Kimi,
    )
    .unwrap();
    let attempt_id = ModelAttemptId::new("attempt-tools").unwrap();
    let events = adapter.normalize(
        &attempt_id,
        &[tool_stream(true, true).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::ToolCallFinalized { .. }))
            .count(),
        2
    );
    let started = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::ToolCallStarted { tool_call_id, .. } => Some(tool_call_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    let accepted = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. } => Some(tool_call_ids),
            _ => None,
        })
        .unwrap();
    assert_eq!(started, accepted.iter().collect::<Vec<_>>());
    assert!(has_acceptance(&events));

    let invalid = adapter.normalize(
        &ModelAttemptId::new("attempt-invalid-tool").unwrap(),
        &[tool_stream(false, true).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&invalid).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&invalid));

    let truncated = adapter.normalize(
        &ModelAttemptId::new("attempt-truncated-tool").unwrap(),
        &[tool_stream(true, false).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&truncated).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert!(!has_acceptance(&truncated));

    let contradictory_stop = adapter.normalize(
        &ModelAttemptId::new("attempt-tool-stop").unwrap(),
        &[tool_stream(true, true)
            .replace(
                "\"finish_reason\":\"tool_calls\"",
                "\"finish_reason\":\"stop\"",
            )
            .into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&contradictory_stop).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&contradictory_stop));

    let tool_reason_without_tools = chat_stream(
        [
            json!({"id":"chat-no-tools","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","content":"text"},"finish_reason":"tool_calls"}]}),
        ],
        true,
    );
    let contradictory_tools = adapter.normalize(
        &ModelAttemptId::new("attempt-tool-reason-without-tools").unwrap(),
        &[tool_reason_without_tools.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&contradictory_tools).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&contradictory_tools));

    let unsupported_type = adapter.normalize(
        &ModelAttemptId::new("attempt-unsupported-tool-type").unwrap(),
        &[tool_stream(true, true)
            .replacen("\"type\":\"function\"", "\"type\":\"custom\"", 1)
            .into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&unsupported_type).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&unsupported_type));

    for (case, stream) in [
        (
            "empty-name",
            tool_stream(true, true).replacen("\"name\":\"read_file\"", "\"name\":\"\"", 1),
        ),
        (
            "duplicate-id",
            tool_stream(true, true).replace("\"call-a\"", "\"call-b\""),
        ),
    ] {
        let invalid_identity = adapter.normalize(
            &ModelAttemptId::new(format!("attempt-{case}")).unwrap(),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&invalid_identity).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
        assert!(!has_acceptance(&invalid_identity));
    }

    let mut output_after_finish = tool_stream(true, false);
    output_after_finish.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"id":"chat-tools","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":" "}}]},"finish_reason":null}]})
    ));
    let late_delta = adapter.normalize(
        &ModelAttemptId::new("attempt-output-after-finish").unwrap(),
        &[output_after_finish.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&late_delta).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&late_delta));
}

#[test]
fn shared_chat_requires_identity_but_trusts_an_explicit_error_frame() {
    let adapter = ChatCompletionsAdapter::new(
        target("custom", "chat_completions"),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();
    for (case, value) in [
        (
            "missing-id",
            json!({"model":"custom-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","content":"text"},"finish_reason":"stop"}]}),
        ),
        (
            "missing-model",
            json!({"id":"chat-missing-model","choices":[{"index":0,"delta":{"role":"assistant","content":"text"},"finish_reason":"stop"}]}),
        ),
    ] {
        let events = adapter.normalize(
            &ModelAttemptId::new(format!("attempt-{case}")).unwrap(),
            &[chat_stream([value], true).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
        assert!(!has_acceptance(&events));
    }

    let failure = adapter.normalize(
        &ModelAttemptId::new("attempt-explicit-error").unwrap(),
        &[chat_stream(
            [json!({"error":{"code":"rate_limit_error","message":"secret raw body"}})],
            false,
        )
        .into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(matches!(
        terminal(&failure).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::RateLimit
    ));
    assert!(!format!("{failure:?}").contains("secret raw body"));
}

fn terminal_events(
    kind: &str,
    dialect: ChatCompletionsDialect,
    reason: &str,
) -> Vec<ProviderEvent> {
    let adapter = ChatCompletionsAdapter::new(target(kind, "chat_completions"), dialect).unwrap();
    let stream = chat_stream(
        [json!({
            "id":"chat-terminal",
            "model":format!("{kind}-fixture-model-v1"),
            "choices":[{"index":0,"delta":{},"finish_reason":reason}],
        })],
        true,
    );
    adapter.normalize(
        &ModelAttemptId::new(format!("attempt-{kind}-{reason}")).unwrap(),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    )
}

#[test]
fn truncated_chat_tool_drops_partial_arguments_and_keeps_final_usage() {
    let adapter = ChatCompletionsAdapter::new(
        target("custom", "chat_completions"),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();
    let stream = chat_stream(
        [
            json!({"id":"chat","model":"custom-fixture-model-v1",
            "choices":[{"index":0,"finish_reason":"length","delta":{
                "role":"assistant","content":"The first part",
                "tool_calls":[{"id":"half","type":"function","index":0,
                    "function":{"name":"read_file","arguments":format!("{{\"path\":\"{}", "x".repeat(65537))}}]
            }}]}),
            json!({"id":"chat","model":"custom-fixture-model-v1","choices":[],
            "usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}),
        ],
        true,
    );
    let events = adapter.normalize(
        &ModelAttemptId::new("partial-chat").unwrap(),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(
        matches!(terminal(&events).cause(), Some(ProviderTerminalCause::Incomplete(reason)) if reason.as_str().contains("output limit"))
    );
    assert!(events.iter().any(|event| matches!(event, ProviderEvent::UsageObserved { usage, .. } if usage.total_tokens() == Some(5))));
    assert!(events.iter().any(|event| matches!(event, ProviderEvent::AssistantTextDelta { fragment, .. } if fragment == "The first part")));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallStarted { .. }
            | ProviderEvent::ToolArgumentsDelta { .. }
            | ProviderEvent::ToolCallFinalized { .. }
            | ProviderEvent::AssistantProposalAccepted { .. }
    )));
}

#[test]
fn dialect_specific_terminal_reasons_are_not_guessed_as_success() {
    let context = terminal_events(
        "zai",
        ChatCompletionsDialect::ZaiGlm,
        "model_context_window_exceeded",
    );
    assert_eq!(
        terminal(&context).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );

    let sensitive = terminal_events("zai", ChatCompletionsDialect::ZaiGlm, "sensitive");
    assert_eq!(
        terminal(&sensitive).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );

    let network = terminal_events("zai", ChatCompletionsDialect::ZaiGlm, "network_error");
    assert!(matches!(
        terminal(&network).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::Transport
    ));

    let overloaded = terminal_events(
        "deepseek",
        ChatCompletionsDialect::DeepSeek,
        "insufficient_system_resource",
    );
    assert!(matches!(
        terminal(&overloaded).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::Overload
    ));
}
