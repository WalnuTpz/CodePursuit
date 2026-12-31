use codepursuit_core::{
    AccountProfileIdentity, ProviderApiSurfaceV1, ProviderDiagnosticDisposition,
    ProviderEndpointV1, ProviderEvent, ProviderFailureClass, ProviderKind, ProviderModelIdentity,
    ProviderTargetV1, ProviderTerminalCause, ProviderTransportOptionsFingerprint, UsageFinality,
    UsageSource,
};
use codepursuit_protocol::{ModelAttemptId, ToolCallId};
use codepursuit_providers::{
    AnthropicMessagesAdapter, ChatCompletionsAdapter, ChatCompletionsDialect,
    GeminiGenerateContentAdapter, NativeProviderAdapter, NativeTransportEnd,
    OpenAiResponsesAdapter,
};
use serde_json::{Value, json};

fn attempt(value: &str) -> ModelAttemptId {
    ModelAttemptId::new(value).unwrap()
}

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
        ProviderApiSurfaceV1::new(surface, "2026-08-19").unwrap(),
        ProviderModelIdentity::new(format!("{kind}-fixture-model-v1")).unwrap(),
        ProviderTransportOptionsFingerprint::new(format!("{kind}-transport-v1")).unwrap(),
    )
}

fn openai_sse(mut values: Vec<Value>) -> String {
    let mut stream = String::new();
    for (sequence, value) in values.iter_mut().enumerate() {
        value.as_object_mut().unwrap().insert(
            "sequence_number".to_owned(),
            Value::from(u64::try_from(sequence).unwrap()),
        );
        let event_type = value.get("type").unwrap().as_str().unwrap();
        stream.push_str(&format!("event: {event_type}\ndata: {value}\n\n"));
    }
    stream
}

fn anthropic_sse(values: Vec<Value>) -> String {
    let mut stream = String::new();
    for value in values {
        let event_type = value.get("type").unwrap().as_str().unwrap();
        stream.push_str(&format!("event: {event_type}\ndata: {value}\n\n"));
    }
    stream
}

fn gemini_sse(values: Vec<Value>) -> String {
    values
        .into_iter()
        .map(gemini_response)
        .map(|value| format!("data: {value}\n\n"))
        .collect()
}

fn gemini_single_sse(value: Value) -> String {
    gemini_sse(vec![value])
}

fn gemini_response(mut value: Value) -> Value {
    value
        .as_object_mut()
        .expect("Gemini fixture response must be an object")
        .entry("responseId")
        .or_insert_with(|| Value::String("gemini-fixture-response-v1".to_owned()));
    value
}

fn gemini_usage_events(usage: Value, transport_end: NativeTransportEnd) -> Vec<ProviderEvent> {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let stream = gemini_single_sse(json!({
        "responseId":"gemini-usage-response",
        "modelVersion":"gemini-fixture-model-v1",
        "candidates":[{
            "index":0,
            "content":{"role":"model","parts":[{"text":"usage fixture"}]},
            "finishReason":"STOP"
        }],
        "usageMetadata":usage
    }));
    adapter.normalize(
        &attempt("gemini-usage-fixture"),
        &[stream.into_bytes()],
        transport_end,
    )
}

fn only_usage(events: &[ProviderEvent]) -> &codepursuit_core::ProviderUsage {
    let mut observed = events.iter().filter_map(|event| match event {
        ProviderEvent::UsageObserved { usage, .. } => Some(usage),
        _ => None,
    });
    let usage = observed.next().expect("expected one usage observation");
    assert!(
        observed.next().is_none(),
        "usage was reported more than once"
    );
    usage
}

fn split_inside(haystack: &str, needle: &str) -> Vec<Vec<u8>> {
    let split = haystack.find(needle).unwrap() + 1;
    vec![
        haystack.as_bytes()[..split].to_vec(),
        haystack.as_bytes()[split..].to_vec(),
    ]
}

fn terminal(events: &[ProviderEvent]) -> &codepursuit_core::ProviderTerminal {
    events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::Terminal { terminal, .. } => Some(terminal),
            _ => None,
        })
        .expect("normalized exchange must contain one terminal fact")
}

fn accepted_tool_ids(events: &[ProviderEvent]) -> Vec<ToolCallId> {
    events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. } => {
                Some(tool_call_ids.clone())
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn has_acceptance(events: &[ProviderEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
}

fn openai_text(response_id: &str, message_id: &str, text: &str) -> String {
    openai_sse(vec![
        json!({"type":"response.created","response":{"id":response_id,"object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":message_id,"type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":message_id,"output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":message_id,"output_index":0,"content_index":0,"delta":text}),
        json!({"type":"response.output_text.done","item_id":message_id,"output_index":0,"content_index":0,"text":text}),
        json!({"type":"response.content_part.done","item_id":message_id,"output_index":0,"content_index":0,"part":{"type":"output_text","text":text,"annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":message_id,"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}}),
        json!({"type":"response.completed","response":{"id":response_id,"object":"response","status":"completed","output":[{"id":message_id,"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}}),
    ])
}

fn openai_service_tier_frames() -> Vec<Value> {
    openai_text("tier-response", "tier-message", "hello")
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

#[test]
fn openai_service_tier_comes_from_confirmed_terminal_without_requiring_usage() {
    let mut adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    adapter
        .set_service_tier(Some(
            codepursuit_core::ProviderServiceTier::new("fast").unwrap(),
        ))
        .unwrap();
    for (actual, expected) in [
        (None, None),
        (Some(Value::Null), None),
        (Some(json!("priority")), Some("priority")),
        (Some(json!("default")), Some("default")),
        (Some(json!("future_Tier-9")), Some("future_Tier-9")),
    ] {
        let mut frames = openai_service_tier_frames();
        frames[0]["response"]["service_tier"] = json!("priority");
        let response = frames.last_mut().unwrap()["response"]
            .as_object_mut()
            .unwrap();
        response.remove("usage");
        if let Some(actual) = actual {
            response.insert("service_tier".to_owned(), actual);
        }
        let events = adapter.normalize(
            &attempt("tier-completed"),
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Completed
        );
        assert_eq!(
            terminal(&events).service_tier().map(|tier| tier.as_str()),
            expected
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
        );
    }

    for (event_type, status, expected_outcome) in [
        (
            "response.incomplete",
            "incomplete",
            codepursuit_core::ModelAttemptOutcome::Incomplete,
        ),
        (
            "response.failed",
            "failed",
            codepursuit_core::ModelAttemptOutcome::Failed,
        ),
    ] {
        let stream = openai_sse(vec![
            json!({"type":"response.created","response":{"id":"tier-response","object":"response","status":"in_progress"}}),
            json!({"type":event_type,"response":{"id":"tier-response","object":"response","status":status,"service_tier":"flex"}}),
        ]);
        let events = adapter.normalize(
            &attempt("tier-failed"),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(terminal(&events).outcome(), expected_outcome);
        assert_eq!(
            terminal(&events).service_tier().map(|tier| tier.as_str()),
            Some("flex")
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
        );
    }
}

#[test]
fn openai_service_tier_rejects_bad_values_and_does_not_complete_unproven_streams() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    for (bad, expected) in [
        (
            json!(17),
            "OpenAI response service_tier must be a string or null",
        ),
        (
            json!({}),
            "OpenAI response service_tier must be a string or null",
        ),
        (
            json!(""),
            "OpenAI response service_tier is an invalid token",
        ),
        (
            json!("bad token"),
            "OpenAI response service_tier is an invalid token",
        ),
        (
            json!("a".repeat(65)),
            "OpenAI response service_tier is an invalid token",
        ),
    ] {
        let mut frames = openai_service_tier_frames();
        frames.last_mut().unwrap()["response"]["service_tier"] = bad;
        let events = adapter.normalize(
            &attempt("tier-invalid"),
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert!(!has_acceptance(&events));
        assert_eq!(terminal(&events).service_tier(), None);
        match terminal(&events).cause() {
            Some(ProviderTerminalCause::Failure(error)) => assert_eq!(error.message(), expected),
            cause => panic!("expected adapter error, got {cause:?}"),
        }
    }

    let mut frames = openai_service_tier_frames();
    frames[0]["response"]["service_tier"] = json!("priority");
    frames.last_mut().unwrap()["response"]["service_tier"] = json!("default");
    let mut bad_tail = openai_sse(frames.clone());
    bad_tail.push_str("data: {bad");
    let events = adapter.normalize(
        &attempt("tier-tail"),
        &[bad_tail.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(terminal(&events).service_tier(), None);
    assert!(!has_acceptance(&events));

    let last = frames.pop().unwrap();
    let events = adapter.normalize(
        &attempt("tier-eof"),
        &[openai_sse(frames.clone()).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(terminal(&events).service_tier(), None);
    frames.push(json!({"type":"response.unrecognized"}));
    frames.push(last);
    let events = adapter.normalize(
        &attempt("tier-unknown"),
        &[openai_sse(frames).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert_eq!(terminal(&events).service_tier(), None);
    assert!(!has_acceptance(&events));
}

fn openai_two_tools(response_id: &str) -> String {
    openai_sse(vec![
        json!({"type":"response.created","response":{"id":response_id,"object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"item-a","type":"function_call","call_id":"call-a","name":"read_file","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"item-a","output_index":0,"delta":"{\"path\":\"A\"}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"item-a","output_index":0,"arguments":"{\"path\":\"A\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"item-a","type":"function_call","call_id":"call-a","name":"read_file","arguments":"{\"path\":\"A\"}"}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"item-b","type":"function_call","call_id":"call-b","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"item-b","output_index":1,"delta":"{\"path\":\"B\"}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"item-b","output_index":1,"name":"read_file","arguments":"{\"path\":\"B\"}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"item-b","type":"function_call","call_id":"call-b","name":"read_file","arguments":"{\"path\":\"B\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":response_id,"object":"response","status":"completed","output":[
            {"id":"item-a","type":"function_call","call_id":"call-a","name":"read_file","arguments":"{\"path\":\"A\"}"},
            {"id":"item-b","type":"function_call","call_id":"call-b","name":"read_file","arguments":"{\"path\":\"B\"}","status":"completed"}
        ]}}),
    ])
}

#[test]
fn openai_live_preview_delivers_new_frames_once_across_partial_chunks() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let attempt_id = attempt("openai-incremental-preview");
    let stream = openai_text("resp-preview", "msg-preview", "A🧶B");
    let split = stream.find("response.output_text.delta").unwrap() + 19;
    let mut chunks = vec![stream.as_bytes()[..split].to_vec()];
    let mut preview = adapter
        .live_preview(&attempt_id)
        .expect("OpenAI Responses should expose a stateful live preview");
    let mut deltas = Vec::new();
    let mut preview_events = Vec::new();

    {
        let chunk = stream.as_bytes()[split..].to_vec();
        let events = preview.push(&chunks).unwrap();
        preview_events.extend(events.clone());
        deltas.extend(events.into_iter().filter_map(|event| match event {
            ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment),
            _ => None,
        }));
        chunks.push(chunk);
    }
    let events = preview.push(&chunks).unwrap();
    preview_events.extend(events.clone());
    deltas.extend(events.into_iter().filter_map(|event| match event {
        ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment),
        _ => None,
    }));

    assert_eq!(deltas, vec!["A🧶B"]);
    assert!(!preview_events.iter().any(|event| {
        matches!(
            event,
            ProviderEvent::AssistantContinuation { .. }
                | ProviderEvent::AssistantProposalAccepted { .. }
                | ProviderEvent::AssistantItemFinalized { .. }
                | ProviderEvent::TransportEnded { .. }
                | ProviderEvent::Terminal { .. }
        )
    }));
    let canonical_events = adapter.normalize(
        &attempt_id,
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&canonical_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
}

#[test]
fn gemini_live_preview_delivers_new_frames_once_across_partial_chunks() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let attempt_id = attempt("gemini-incremental-preview");
    let stream = gemini_sse(vec![
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"gemini-private-thought","thought":true,"thoughtSignature":"gemini-private-signature"}]}}]}),
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"A🧶"}]}}]}),
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[
            {"text":"B"},
            {"functionCall":{"name":"read_file","args":{"path":"A"}}}
        ]}}]}),
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[
            {"functionCall":{"name":"read_file","args":{"path":"B"}}}
        ]},"finishReason":"STOP"}]}),
        json!({"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}}),
    ]);
    let split = stream.find("🧶").unwrap() + 1;
    let mut chunks = vec![stream.as_bytes()[..split].to_vec()];
    let mut preview = adapter
        .live_preview(&attempt_id)
        .expect("Gemini GenerateContent should expose a stateful live preview");
    let mut deltas = Vec::new();
    let mut preview_events = Vec::new();

    let events = preview.push(&chunks).unwrap();
    preview_events.extend(events.clone());
    deltas.extend(events.into_iter().filter_map(|event| match event {
        ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment),
        _ => None,
    }));
    chunks.push(stream.as_bytes()[split..].to_vec());

    let events = preview.push(&chunks).unwrap();
    preview_events.extend(events.clone());
    deltas.extend(events.into_iter().filter_map(|event| match event {
        ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment),
        _ => None,
    }));

    let events = preview.push(&chunks).unwrap();
    preview_events.extend(events.clone());
    deltas.extend(events.into_iter().filter_map(|event| match event {
        ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment),
        _ => None,
    }));

    assert_eq!(deltas, vec!["A🧶", "B"]);
    let preview_tool_ids = preview_events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::ToolCallStarted { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        preview_tool_ids,
        vec![
            ToolCallId::new("gemini-gemini-incremental-preview-0-3").unwrap(),
            ToolCallId::new("gemini-gemini-incremental-preview-0-4").unwrap(),
        ]
    );
    assert!(!format!("{preview_events:?}").contains("gemini-private"));
    assert!(!preview_events.iter().any(|event| {
        matches!(
            event,
            ProviderEvent::AssistantContinuation { .. }
                | ProviderEvent::AssistantProposalAccepted { .. }
                | ProviderEvent::AssistantItemFinalized { .. }
                | ProviderEvent::TransportEnded { .. }
                | ProviderEvent::Terminal { .. }
        )
    }));
    let canonical_events = adapter.normalize(
        &attempt_id,
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        accepted_tool_ids(&canonical_events),
        preview_tool_ids,
        "canonical acceptance must retain preview Tool identity and order",
    );
    assert_eq!(
        terminal(&canonical_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(canonical_events.iter().any(|event| matches!(
        event,
        ProviderEvent::UsageObserved { usage, .. }
            if usage.finality() == UsageFinality::Final
    )));
}

#[test]
fn openai_uses_real_sse_frames_split_unicode_and_atomic_parallel_tool_acceptance() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let stream = openai_text("resp-text", "msg-text", "A🧶B").replace('\n', "\r\n");
    let events = adapter.normalize(
        &attempt("openai-text"),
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

    let bare_cr = openai_text("resp-bare-cr", "msg-bare-cr", "bare-cr").replace('\n', "\r");
    let events = adapter.normalize(
        &attempt("openai-bare-cr"),
        &[bare_cr.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::UsageObserved { usage, .. }
            if usage.source() == UsageSource::ProviderReported
                && usage.finality() == UsageFinality::Final
                && usage.total_tokens() == Some(7)
    )));

    let events = adapter.normalize(
        &attempt("openai-tools"),
        &[openai_two_tools("resp-tools").into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![
            ToolCallId::new("call-a").unwrap(),
            ToolCallId::new("call-b").unwrap()
        ]
    );

    let contradicted_tool = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-contradicted-tool","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"contradicted-item","type":"function_call","call_id":"contradicted-call","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"contradicted-item","output_index":0,"name":"read_file","arguments":"{\"path\":\"A\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"contradicted-item","type":"function_call","call_id":"contradicted-call","name":"read_file","arguments":"{\"path\":\"A\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp-contradicted-tool","object":"response","status":"completed","output":[]}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-terminal-output-contradiction"),
        &[contradicted_tool.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));

    let mut unterminated = openai_text("resp-tail", "msg-tail", "tail");
    unterminated.truncate(unterminated.len() - 1);
    let events = adapter.normalize(
        &attempt("openai-unterminated-frame"),
        &[unterminated.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
}

#[test]
fn openai_finalizes_only_explicit_commentary_as_progress_in_a_multi_message_response() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let attempt_id = attempt("openai-message-phases");
    for first_phase in [Some("commentary"), None] {
        let mut frames = vec![
            json!({"type":"response.created","response":{"id":"resp-phases","object":"response","status":"in_progress"}}),
        ];
        let mut output = Vec::new();
        for (index, (id, text, phase)) in [
            ("msg-first", "Checking the test report.", first_phase),
            (
                "msg-answer",
                r#"{"status":"pass","failed":0}"#,
                Some("final_answer"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut item = json!({"id":id,"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]});
            if let Some(phase) = phase {
                item["phase"] = json!(phase);
            }
            frames.extend([
                json!({"type":"response.output_item.added","output_index":index,"item":{"id":id,"type":"message","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.content_part.added","item_id":id,"output_index":index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                json!({"type":"response.output_text.delta","item_id":id,"output_index":index,"content_index":0,"delta":text}),
                json!({"type":"response.output_text.done","item_id":id,"output_index":index,"content_index":0,"text":text}),
                json!({"type":"response.content_part.done","item_id":id,"output_index":index,"content_index":0,"part":{"type":"output_text","text":text,"annotations":[]}}),
                json!({"type":"response.output_item.done","output_index":index,"item":item}),
            ]);
            output.push(item);
        }
        frames.push(json!({"type":"response.completed","response":{"id":"resp-phases","object":"response","status":"completed","output":output}}));
        let events = adapter.normalize(
            &attempt_id,
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Completed
        );
        let finalized = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantCommentaryFinalized {
                    attempt_id,
                    assistant_item_id,
                } => Some((attempt_id, assistant_item_id.as_str(), true)),
                ProviderEvent::AssistantItemFinalized {
                    attempt_id,
                    assistant_item_id,
                } => Some((attempt_id, assistant_item_id.as_str(), false)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            finalized,
            [
                (&attempt_id, "msg-first", first_phase == Some("commentary")),
                (&attempt_id, "msg-answer", false),
            ]
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::AssistantProposalAccepted { assistant_item_ids, .. }
                if matches!(assistant_item_ids.as_slice(), [first, answer]
                    if first.as_str() == "msg-first" && answer.as_str() == "msg-answer")
        )));
    }
}

#[test]
fn openai_rejects_done_output_metadata_mismatch_without_a_continuation_carrier() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let message_phase_mismatch = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-phase-mismatch","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-phase-mismatch","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg-phase-mismatch","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg-phase-mismatch","output_index":0,"content_index":0,"delta":"visible"}),
        json!({"type":"response.output_text.done","item_id":"msg-phase-mismatch","output_index":0,"content_index":0,"text":"visible"}),
        json!({"type":"response.content_part.done","item_id":"msg-phase-mismatch","output_index":0,"content_index":0,"part":{"type":"output_text","text":"visible","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg-phase-mismatch","type":"message","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"visible"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-phase-mismatch","object":"response","status":"completed","output":[{"id":"msg-phase-mismatch","type":"message","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"visible"}]}]}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-phase-mismatch"),
        &[message_phase_mismatch.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );

    let malformed_message_phase = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-phase-shape","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-phase-shape","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg-phase-shape","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg-phase-shape","output_index":0,"content_index":0,"delta":"visible"}),
        json!({"type":"response.output_text.done","item_id":"msg-phase-shape","output_index":0,"content_index":0,"text":"visible"}),
        json!({"type":"response.content_part.done","item_id":"msg-phase-shape","output_index":0,"content_index":0,"part":{"type":"output_text","text":"visible","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg-phase-shape","type":"message","role":"assistant","status":"completed","phase":7,"content":[{"type":"output_text","text":"visible"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-phase-shape","object":"response","status":"completed","output":[{"id":"msg-phase-shape","type":"message","role":"assistant","status":"completed","phase":7,"content":[{"type":"output_text","text":"visible"}]}]}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-phase-shape"),
        &[malformed_message_phase.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );

    let reasoning_encrypted_content_mismatch = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-encrypted-mismatch","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"reason-encrypted-mismatch","type":"reasoning","summary":[],"encrypted_content":"cipher-done"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-encrypted-mismatch","type":"reasoning","summary":[],"encrypted_content":"cipher-done"}}),
        json!({"type":"response.completed","response":{"id":"resp-encrypted-mismatch","object":"response","status":"completed","output":[{"id":"reason-encrypted-mismatch","type":"reasoning","summary":[],"encrypted_content":"cipher-completed"}]}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-encrypted-content-mismatch"),
        &[reasoning_encrypted_content_mismatch.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
}

fn openai_reasoning_and_tool_frames() -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp-reason-tool","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"reason-tool-1","type":"reasoning","summary":[],"encrypted_content":"openai-encrypted-reasoning-secret-canary"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-tool-1","type":"reasoning","summary":[],"encrypted_content":"openai-encrypted-reasoning-secret-canary"}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"reason-tool-call","type":"function_call","call_id":"reason-tool-call-id","name":"read_file","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"reason-tool-call","output_index":1,"delta":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"reason-tool-call","output_index":1,"arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"reason-tool-call","type":"function_call","call_id":"reason-tool-call-id","name":"read_file","arguments":"{\"path\":\"README.md\"}"}}),
        json!({"type":"response.completed","response":{"id":"resp-reason-tool","object":"response","status":"completed","output":[
            {"id":"reason-tool-1","type":"reasoning","summary":[],"encrypted_content":"openai-encrypted-reasoning-secret-canary"},
            {"id":"reason-tool-call","type":"function_call","call_id":"reason-tool-call-id","name":"read_file","arguments":"{\"path\":\"README.md\"}"}
        ]}}),
    ]
}

fn assert_reported_model_mismatch(events: &[ProviderEvent]) {
    assert!(!has_acceptance(events));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantContinuation { .. }
            | ProviderEvent::ContinuationOffered { .. }
            | ProviderEvent::ToolCallStarted { .. }
            | ProviderEvent::ToolArgumentsDelta { .. }
            | ProviderEvent::ToolCallFinalized { .. }
    )));
    let Some(ProviderTerminalCause::Failure(error)) = terminal(events).cause() else {
        panic!("a model mismatch must fail the attempt");
    };
    assert!(error.message().contains("model does not match"));
    assert!(error.retry_advice().is_none());
    assert!(!format!("{events:?}").contains("canary"));
    let usage = only_usage(events);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.total_tokens(), Some(5));
}

#[test]
fn model_alias_accepts_stable_text_without_replaying_native_metadata() {
    let openai =
        target("openai", "responses").with_model(ProviderModelIdentity::new("gpt-4o").unwrap());
    let adapter = OpenAiResponsesAdapter::new(openai).unwrap();
    let mut frames = openai_service_tier_frames();
    frames[0]["response"]["model"] = json!("gpt-4o-2024-08-06");
    frames.last_mut().unwrap()["response"]["model"] = json!("gpt-4o-2024-08-06");
    let normalize = |frames| {
        adapter.normalize(
            &attempt("dated-alias"),
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        )
    };
    let public_text = |events: &[ProviderEvent], expected: &str| {
        assert!(has_acceptance(events), "{events:?}");
        assert!(events.iter().any(|event| matches!(event, ProviderEvent::AssistantTextDelta { fragment, .. } if fragment == expected)));
        assert!(!events.iter().any(|event| matches!(
            event,
            ProviderEvent::AssistantContinuation { .. } | ProviderEvent::ContinuationOffered { .. }
        )));
    };
    let events = normalize(frames.clone());
    public_text(&events, "hello");
    assert_eq!(only_usage(&events).total_tokens(), Some(7));
    frames[0]["response"]["model"] = json!("gpt-4o-2024-05-13");
    assert!(!has_acceptance(&normalize(frames)));
    let gemini = target("gemini", "generate_content")
        .with_model(ProviderModelIdentity::new("gemini-flash-latest").unwrap());
    let adapter = GeminiGenerateContentAdapter::new(gemini).unwrap();
    let stream = gemini_single_sse(json!({
        "modelVersion":"gemini-2.5-flash",
        "candidates":[{"index":0,"content":{"parts":[{"text":"answer"}]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("latest-alias"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    public_text(&events, "answer");
}

#[test]
fn official_alias_accepts_tools_but_private_history_belongs_to_the_snapshot() {
    let selected = ProviderModelIdentity::new("gpt-4o").unwrap();
    let snapshot = ProviderModelIdentity::new("gpt-4o-2024-08-06").unwrap();
    for (origin, path, reported, accepted) in [
        ("https://api.openai.com", "/v1", snapshot.as_str(), true),
        ("https://api.openai.com", "/v1", "gpt-4o-2024-05-13", false),
        (
            "https://api.openai.com",
            "/other/v1",
            snapshot.as_str(),
            false,
        ),
        ("https://proxy.invalid", "/v1", snapshot.as_str(), false),
    ] {
        let target = ProviderTargetV1::new(
            ProviderKind::new("openai").unwrap(),
            ProviderEndpointV1::new(origin, path, "configured-route").unwrap(),
            AccountProfileIdentity::profile("test").unwrap(),
            ProviderApiSurfaceV1::new("responses", "responses-v1").unwrap(),
            selected.clone(),
            ProviderTransportOptionsFingerprint::new("wire").unwrap(),
        );
        let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
        let mut frames = openai_reasoning_and_tool_frames();
        frames[0]["response"]["model"] = json!(reported);
        frames.last_mut().unwrap()["response"]["model"] = json!(reported);
        let events = adapter.normalize(
            &attempt("alias-tool"),
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(has_acceptance(&events), accepted);
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::ToolCallFinalized { .. })),
            accepted
        );
        if accepted {
            let retained = events
                .iter()
                .find_map(|e| match e {
                    ProviderEvent::AssistantContinuation { continuation, .. } => Some(continuation),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                retained.origin(),
                Some((&target.connection_digest(), &snapshot))
            );
            assert!(!codepursuit_providers::permits_native_replay(&target, retained).unwrap());
            assert!(
                codepursuit_providers::permits_native_replay(
                    &target.with_model(snapshot.clone()),
                    retained
                )
                .unwrap()
            );
        }
    }
}

fn official_target(kind: &str, surface: &str, revision: &str, model: &str) -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new(kind).unwrap(),
        ProviderEndpointV1::new(format!("https://api.{kind}.com"), "/v1", "official").unwrap(),
        AccountProfileIdentity::profile("account").unwrap(),
        ProviderApiSurfaceV1::new(surface, revision).unwrap(),
        ProviderModelIdentity::new(model).unwrap(),
        ProviderTransportOptionsFingerprint::new("wire").unwrap(),
    )
}

#[test]
fn alias_without_a_serving_version_does_not_authorize_private_history() {
    let target = official_target("openai", "responses", "responses-v1", "gpt-4o");
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    for model in [None, Some("gpt-4o")] {
        let mut frames = openai_reasoning_and_tool_frames();
        if let Some(model) = model {
            frames.last_mut().unwrap()["response"]["model"] = json!(model);
        }
        let events = adapter.normalize(
            &attempt("unresolved-alias"),
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert!(!has_acceptance(&events));
        assert!(!events.iter().any(|e| matches!(
            e,
            ProviderEvent::AssistantContinuation { .. } | ProviderEvent::ToolCallFinalized { .. }
        )));
    }
    let old = codepursuit_core::AssistantContinuation::new("private".into())
        .with_origin(target.connection_digest(), target.model().clone());
    assert!(!codepursuit_providers::permits_native_replay(&target, &old).unwrap());
}

#[test]
fn alias_known_snapshot_keeps_only_standalone_public_text() {
    let adapter = OpenAiResponsesAdapter::new(official_target(
        "openai",
        "responses",
        "responses-v1",
        "gpt-4o",
    ))
    .unwrap();
    let mut frames = openai_service_tier_frames();
    frames.last_mut().unwrap()["response"]["model"] = json!("gpt-4o-2024-08-06");
    let events = adapter.normalize(
        &attempt("resolved-alias"),
        &[openai_sse(frames).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProviderEvent::AssistantContinuation { .. }))
    );
}

#[test]
fn alias_gemini_accepts_equivalent_resource_names_in_one_response() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let stream = gemini_sse(vec![
        json!({"modelVersion":"models/gemini-fixture-model-v1","candidates":[{"index":0,"content":{"parts":[{"text":"a"}]}}]}),
        json!({"modelVersion":"gemini-fixture-model-v1","candidates":[{"index":0,"content":{"parts":[{"text":"b"}]},"finishReason":"STOP"}]}),
    ]);
    let events = adapter.normalize(
        &attempt("gemini-equivalent"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(has_acceptance(&events));
}

#[test]
fn alias_anthropic_preview_and_final_agree_on_a_documented_snapshot() {
    let adapter = AnthropicMessagesAdapter::new(official_target(
        "anthropic",
        "messages",
        "2023-06-01",
        "claude-sonnet-4-5",
    ))
    .unwrap();
    let body = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-alias","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-5-20250929","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ]);
    let chunks = [body.into_bytes()];
    let id = attempt("anthropic-alias-preview");
    let mut live = adapter.live_preview(&id).unwrap();
    let preview = live.push(&chunks).unwrap();
    assert!(preview.iter().any(
        |event| matches!(event,ProviderEvent::AssistantTextDelta{fragment,..} if fragment=="hello")
    ));
    let events = adapter.normalize(&id, &chunks, NativeTransportEnd::CleanEof);
    assert!(has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProviderEvent::AssistantContinuation { .. }))
    );
}

#[test]
fn openai_reported_model_mismatch_rejects_encrypted_reasoning_and_tool() {
    let target = target("openai", "responses");
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    let mut frames = openai_reasoning_and_tool_frames();
    let completed = frames.len() - 1;
    frames[completed]["response"]["usage"] =
        json!({"input_tokens":2,"output_tokens":3,"total_tokens":5});
    let normalize = |frames| {
        adapter.normalize(
            &attempt("openai-mismatch"),
            &[openai_sse(frames).into_bytes()],
            NativeTransportEnd::CleanEof,
        )
    };
    frames[completed]["response"]["model"] = json!("other-model-canary");
    let events = normalize(frames.clone());
    assert_reported_model_mismatch(&events);
    let models = terminal(&events).models().unwrap();
    assert_eq!(models.requested(), target.model());
    assert_eq!(models.reported().unwrap().as_str(), "other-model-canary");
    frames[0]["response"]["model"] = json!("other-model-canary");
    frames[completed]["response"]["model"] = json!(target.model().as_str());
    let events = normalize(frames.clone());
    assert_reported_model_mismatch(&events);
    assert_eq!(terminal(&events).models().unwrap().reported(), None);
    frames[0]["response"]["model"] = json!(target.model().as_str());
    assert!(has_acceptance(&normalize(frames)));
}

#[test]
fn unverified_frames_cannot_set_the_serving_model_or_price_key() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let mut frames = openai_service_tier_frames();
    frames[3]["response"] = json!({"id":"wrong-response","model":"foreign-model"});
    let events = adapter.normalize(
        &attempt("spoofed-model"),
        &[openai_sse(frames).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(only_usage(&events).total_tokens(), Some(7));
    assert_eq!(terminal(&events).models().unwrap().reported(), None);
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let stream = gemini_sse(vec![
        json!({"responseId":"response","candidates":[{"index":0,"content":{"parts":[{"text":"part"}]},"finishReason":"MAX_TOKENS"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}}),
        json!({"responseId":"different","modelVersion":"foreign-model"}),
    ]);
    let events = adapter.normalize(
        &attempt("bad-tail"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(only_usage(&events).total_tokens(), Some(5));
    assert_eq!(terminal(&events).models().unwrap().reported(), None);
}

#[test]
fn gemini_reported_model_mismatch_ignores_the_models_resource_prefix() {
    for (selected, reported) in [
        ("models/gemini-a", "gemini-a"),
        ("gemini-a", "models/gemini-a"),
    ] {
        let target = target("gemini", "generate_content")
            .with_model(ProviderModelIdentity::new(selected).unwrap());
        let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
        let stream = gemini_single_sse(json!({
            "modelVersion":reported,
            "candidates":[{"index":0,"content":{"parts":[
                {"text":"answer","thoughtSignature":"signature-canary"}
            ]},"finishReason":"STOP"}]
        }));
        let events = adapter.normalize(
            &attempt("gemini-model-resource"),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events)
                .models()
                .unwrap()
                .reported()
                .unwrap()
                .as_str(),
            reported
        );
        assert!(has_acceptance(&events));
        assert!(events.iter().any(|event| matches!(event,
            ProviderEvent::AssistantContinuation { continuation, .. }
                if continuation.origin() == Some((&target.connection_digest(), target.model()))
        )));
    }
}

#[test]
fn gemini_reported_model_mismatch_rejects_signed_tool_and_checkpoint() {
    let target = target("gemini", "generate_content");
    let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
    let adapter: &dyn NativeProviderAdapter = &adapter;
    let request = codepursuit_core::ProviderRequest::Start {
        attempt_id: attempt("gemini-mismatch"),
        context: codepursuit_core::ContextCompiler::default()
            .compile(codepursuit_protocol::ContextEpoch(1), &[])
            .unwrap(),
    };
    let encoded = adapter
        .encode_request(&request, std::num::NonZeroU32::new(70_000))
        .unwrap();
    for reason in ["STOP", "CONTINUATION"] {
        let mut frame = json!({
            "modelVersion":target.model().as_str(),
            "candidates":[{"index":0,"content":{"parts":[{
                "functionCall":{"id":"call","name":"read_file","args":{}},
                "thoughtSignature":"signature-canary"
            }]},"finishReason":reason}],
            "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}
        });
        if reason == "CONTINUATION" {
            frame["candidates"][0]["continuationToken"] = json!("token-canary");
        }
        let normalize = |frames| {
            adapter.normalize_for_encoded_request(
                &request,
                &encoded,
                &target,
                request.attempt_id(),
                &[gemini_sse(frames).into_bytes()],
                NativeTransportEnd::CleanEof,
            )
        };
        let matched = normalize(vec![frame.clone()]);
        if reason == "CONTINUATION" {
            assert!(
                matched
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
            );
        } else {
            assert!(has_acceptance(&matched));
        }
        assert_reported_model_mismatch(&normalize(vec![
            json!({"modelVersion":"other-model-canary","candidates":[{"index":0,"content":{"parts":[{"text":"first"}]}}]}),
            frame.clone(),
        ]));
        assert_reported_model_mismatch(&normalize(vec![
            frame.clone(),
            json!({"modelVersion":"other-model-canary","usageMetadata":frame["usageMetadata"]}),
        ]));
        frame["modelVersion"] = json!("other-model-canary");
        assert_reported_model_mismatch(&normalize(vec![frame]));
    }
}

#[test]
fn openai_replays_reasoning_and_tool_output_without_exposing_private_payloads() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let reasoning_and_text = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-reason","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"reason-1","type":"reasoning","summary":[]}}),
        json!({"type":"response.content_part.added","item_id":"reason-1","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":""}}),
        json!({"type":"response.reasoning_text.delta","item_id":"reason-1","output_index":0,"content_index":0,"delta":"hidden-raw-reasoning-canary"}),
        json!({"type":"response.reasoning_text.done","item_id":"reason-1","output_index":0,"content_index":0,"text":"hidden-raw-reasoning-canary"}),
        json!({"type":"response.content_part.done","item_id":"reason-1","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":"hidden-raw-reasoning-canary"}}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"reason-1","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"reason-1","output_index":0,"summary_index":0,"delta":"hidden-reasoning-canary"}),
        json!({"type":"response.reasoning_summary_text.done","item_id":"reason-1","output_index":0,"summary_index":0,"text":"hidden-reasoning-canary"}),
        json!({"type":"response.reasoning_summary_part.done","item_id":"reason-1","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"hidden-reasoning-canary"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-1","type":"reasoning","status":null,"summary":[{"type":"summary_text","text":"hidden-reasoning-canary"}],"content":[{"type":"reasoning_text","text":"hidden-raw-reasoning-canary"}],"encrypted_content":null}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg-visible","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg-visible","output_index":1,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg-visible","output_index":1,"content_index":0,"delta":"visible"}),
        json!({"type":"response.output_text.done","item_id":"msg-visible","output_index":1,"content_index":0,"text":"visible"}),
        json!({"type":"response.content_part.done","item_id":"msg-visible","output_index":1,"content_index":0,"part":{"type":"output_text","text":"visible","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg-visible","type":"message","role":"assistant","status":"completed","phase":null,"content":[{"type":"output_text","text":"visible"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-reason","object":"response","status":"completed","output":[
            {"id":"reason-1","type":"reasoning","summary":[{"type":"summary_text","text":"hidden-reasoning-canary"}],"content":[{"type":"reasoning_text","text":"hidden-raw-reasoning-canary"}]},
            {"id":"msg-visible","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"visible"}]}
        ]}}),
    ]);
    let reasoning_and_text_for_preview = reasoning_and_text.clone();
    let events = adapter.normalize(
        &attempt("openai-reasoning"),
        &[reasoning_and_text.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(!format!("{events:?}").contains("hidden-reasoning-canary"));
    assert!(!format!("{events:?}").contains("hidden-raw-reasoning-canary"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::PublicReasoningDelta { .. }))
    );

    let preview_attempt = attempt("openai-reasoning-preview");
    let mut preview = adapter.live_preview(&preview_attempt).unwrap();
    let preview_bytes = reasoning_and_text_for_preview.into_bytes();
    let split = preview_bytes.len() / 2;
    let mut preview_chunks = vec![preview_bytes[..split].to_vec()];
    let mut preview_events = preview.push(&preview_chunks).unwrap();
    preview_chunks.push(preview_bytes[split..].to_vec());
    preview_events.extend(preview.push(&preview_chunks).unwrap());
    assert_eq!(
        preview_events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                _ => None,
            })
            .collect::<String>(),
        "visible"
    );
    assert!(!format!("{preview_events:?}").contains("hidden-reasoning-canary"));
    assert!(!format!("{preview_events:?}").contains("hidden-raw-reasoning-canary"));
    assert!(!preview_events.iter().any(|event| {
        matches!(
            event,
            ProviderEvent::AssistantContinuation { .. }
                | ProviderEvent::AssistantProposalAccepted { .. }
                | ProviderEvent::Terminal { .. }
        )
    }));

    let interrupted_summary_cannot_be_revived = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-reason-interrupted","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"reason-interrupted","type":"reasoning","summary":[]}}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"reason-interrupted","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"reason-interrupted","output_index":0,"summary_index":0,"delta":"interrupted-summary-canary"}),
        json!({"type":"response.reasoning_summary_part.done","item_id":"reason-interrupted","output_index":0,"summary_index":0,"status":"incomplete","part":{"type":"summary_text","text":"interrupted-summary-canary"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-interrupted","type":"reasoning","status":null,"summary":[{"type":"summary_text","text":"interrupted-summary-canary"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-reason-interrupted","object":"response","status":"completed","output":[{"id":"reason-interrupted","type":"reasoning","summary":[{"type":"summary_text","text":"interrupted-summary-canary"}]}]}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-reasoning-summary-revival"),
        &[interrupted_summary_cannot_be_revived.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
    assert!(!format!("{events:?}").contains("interrupted-summary-canary"));

    let mut authoritative_incomplete_summary = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-reason-incomplete","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"reason-incomplete","type":"reasoning","summary":[]}}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"reason-incomplete","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"reason-incomplete","output_index":0,"summary_index":0,"delta":"authoritative-incomplete-summary-canary"}),
        json!({"type":"response.reasoning_summary_part.done","item_id":"reason-incomplete","output_index":0,"summary_index":0,"status":"incomplete","part":{"type":"summary_text","text":"authoritative-incomplete-summary-canary"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"reason-incomplete","type":"reasoning","status":"incomplete","summary":[{"type":"summary_text","text":"authoritative-incomplete-summary-canary"}]}}),
        json!({"type":"response.incomplete","response":{"id":"resp-reason-incomplete","object":"response","status":"incomplete","output":[{"id":"reason-incomplete","type":"reasoning","status":"incomplete","summary":[{"type":"summary_text","text":"authoritative-incomplete-summary-canary"}]}]}}),
    ]);
    authoritative_incomplete_summary.push_str("data: [DONE]\n\n");
    let events = adapter.normalize(
        &attempt("openai-authoritative-incomplete-summary"),
        &[authoritative_incomplete_summary.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
    assert!(!format!("{events:?}").contains("authoritative-incomplete-summary-canary"));

    let reasoning_and_tool = openai_sse(openai_reasoning_and_tool_frames());
    let reasoning_and_tool_for_preview = reasoning_and_tool.clone();
    let events = adapter.normalize(
        &attempt("openai-reasoning-tool"),
        &[reasoning_and_tool.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(has_acceptance(&events));
    let continuation = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantContinuation { continuation, .. } => {
                Some(continuation.as_str())
            }
            _ => None,
        })
        .expect("completed reasoning and Tool response must carry native output");
    let carrier: Value = serde_json::from_str(continuation).unwrap();
    assert_eq!(carrier["schema"], "skein.openai.responses.output.v1");
    assert_eq!(carrier["output"][0]["type"], "reasoning");
    assert_eq!(
        carrier["output"][0]["encrypted_content"],
        "openai-encrypted-reasoning-secret-canary"
    );
    assert_eq!(carrier["output"][1]["type"], "function_call");
    assert!(!format!("{events:?}").contains("openai-encrypted-reasoning-secret-canary"));

    let preview_attempt = attempt("openai-reasoning-tool-preview");
    let mut preview = adapter.live_preview(&preview_attempt).unwrap();
    let preview_bytes = reasoning_and_tool_for_preview.into_bytes();
    let split = preview_bytes.len() / 2;
    let mut preview_chunks = vec![preview_bytes[..split].to_vec()];
    let mut preview_events = preview.push(&preview_chunks).unwrap();
    preview_chunks.push(preview_bytes[split..].to_vec());
    preview_events.extend(preview.push(&preview_chunks).unwrap());
    assert!(preview_events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallFinalized { tool_call_id, arguments, .. }
            if tool_call_id.as_str() == "reason-tool-call-id"
                && arguments == r#"{"path":"README.md"}"#
    )));
    assert!(!format!("{preview_events:?}").contains("openai-encrypted-reasoning-secret-canary"));
    assert!(!preview_events.iter().any(|event| {
        matches!(
            event,
            ProviderEvent::AssistantContinuation { .. }
                | ProviderEvent::AssistantProposalAccepted { .. }
                | ProviderEvent::Terminal { .. }
        )
    }));

    let program_routed_tool = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-program-tool","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"program-tool-item","type":"function_call","call_id":"program-tool-call","name":"read_file","arguments":"","caller":{"type":"program","caller_id":"program-routing-secret-canary"}}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-program-routed-tool"),
        &[program_routed_tool.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("program-routing-secret-canary"));

    let refusal = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-refusal","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-refusal","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg-refusal","output_index":0,"content_index":0,"part":{"type":"refusal","refusal":""}}),
        json!({"type":"response.refusal.delta","item_id":"msg-refusal","output_index":0,"content_index":0,"delta":"refusal-secret-canary"}),
        json!({"type":"response.refusal.done","item_id":"msg-refusal","output_index":0,"content_index":0,"refusal":"refusal-secret-canary"}),
        json!({"type":"response.content_part.done","item_id":"msg-refusal","output_index":0,"content_index":0,"part":{"type":"refusal","refusal":"refusal-secret-canary"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg-refusal","type":"message","role":"assistant","status":"completed","content":[{"type":"refusal","refusal":"refusal-secret-canary"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-refusal","object":"response","status":"completed","output":[
            {"id":"msg-refusal","type":"message","role":"assistant","status":"completed","content":[{"type":"refusal","refusal":"refusal-secret-canary"}]}
        ]}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-refusal"),
        &[refusal.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
    );
    assert!(!format!("{events:?}").contains("refusal-secret-canary"));

    for invalid_status in [None, Some("incomplete")] {
        let item = match invalid_status {
            Some(status) => {
                json!({"id":"status-message","type":"message","role":"assistant","status":status})
            }
            None => json!({"id":"status-message","type":"message","role":"assistant"}),
        };
        let invalid = openai_sse(vec![
            json!({"type":"response.created","response":{"id":"resp-status","object":"response","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"status-message","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp-status","object":"response","status":"completed"}}),
        ]);
        let events = adapter.normalize(
            &attempt("openai-invalid-item-status"),
            &[invalid.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert!(!has_acceptance(&events));
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
    }

    let wrong_response_status = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-wrong-status","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"wrong-status-message","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"wrong-status-message","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"wrong-status-message","output_index":0,"content_index":0,"delta":"done"}),
        json!({"type":"response.output_text.done","item_id":"wrong-status-message","output_index":0,"content_index":0,"text":"done"}),
        json!({"type":"response.content_part.done","item_id":"wrong-status-message","output_index":0,"content_index":0,"part":{"type":"output_text","text":"done","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"wrong-status-message","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-wrong-status","object":"response","status":"incomplete"}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-invalid-response-status"),
        &[wrong_response_status.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );

    for (case, field) in [
        ("error", "error"),
        ("incomplete-details", "incomplete_details"),
    ] {
        let mut completed = json!({"type":"response.completed","response":{
            "id":"resp-contradictory-completed",
            "object":"response",
            "status":"completed",
            "output":[{"id":"contradictory-call-item","type":"function_call","call_id":"contradictory-call","name":"read_file","arguments":"{}"}]
        }});
        completed
            .get_mut("response")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(field.to_owned(), json!({"type":"non_success"}));
        let invalid = openai_sse(vec![
            json!({"type":"response.created","response":{"id":"resp-contradictory-completed","object":"response","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"contradictory-call-item","type":"function_call","call_id":"contradictory-call","name":"read_file","arguments":""}}),
            json!({"type":"response.function_call_arguments.done","item_id":"contradictory-call-item","output_index":0,"arguments":"{}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"contradictory-call-item","type":"function_call","call_id":"contradictory-call","name":"read_file","arguments":"{}"}}),
            completed,
        ]);
        let events = adapter.normalize(
            &attempt(&format!("openai-completed-{case}")),
            &[invalid.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
        assert!(!has_acceptance(&events));
    }

    let stream_error = openai_sse(vec![json!({
        "type":"error",
        "code":"rate_limit_exceeded",
        "message":"stream-error-secret-canary"
    })]);
    let events = adapter.normalize(
        &attempt("openai-stream-error"),
        &[stream_error.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::RateLimit
    ));
    assert!(!format!("{events:?}").contains("stream-error-secret-canary"));
}

#[test]
fn openai_rejects_contradictory_identity_and_redacts_errors() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let invalid_created = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"shape-response","object":"response","status":"queued"}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-invalid-created-shape"),
        &[invalid_created.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );

    let invalid_annotation = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"shape-response","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"shape-message","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"shape-message","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.annotation.added","item_id":"wrong","output_index":0,"content_index":0,"annotation_index":0,"annotation":{"type":"url_citation"}}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-invalid-annotation-identity"),
        &[invalid_annotation.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));

    let missing_code_error = openai_sse(vec![json!({
        "type":"error",
        "message":"openai-missing-code-secret-canary"
    })]);
    let events = adapter.normalize(
        &attempt("openai-missing-error-code"),
        &[missing_code_error.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::ProviderError
    ));
    assert!(!format!("{events:?}").contains("openai-missing-code-secret-canary"));

    let mismatched_text_done = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"shape-text","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"shape-text-message","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"shape-text-message","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"shape-text-message","output_index":0,"content_index":0,"delta":"one"}),
        json!({"type":"response.output_text.done","item_id":"shape-text-message","output_index":0,"content_index":0,"text":"different"}),
    ]);
    let events = adapter.normalize(
        &attempt("openai-mismatched-output-text"),
        &[mismatched_text_done.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
}

#[test]
fn anthropic_requires_named_sse_message_stop_and_accepts_parallel_tools_atomically() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let complete = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-tools","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call-a","name":"read_file","input":{},"caller":{"type":"direct"}}}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call-b","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"A\"}"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"B\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":6}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-tools"),
        &[complete.clone().into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![
            ToolCallId::new("call-a").unwrap(),
            ToolCallId::new("call-b").unwrap()
        ]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::UsageObserved { usage, .. }
            if usage.finality() == UsageFinality::Final && usage.total_tokens() == Some(11)
    )));

    let no_arguments = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-no-arguments","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"anthropic-no-arguments","name":"get_status","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-no-arguments"),
        &[no_arguments.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![ToolCallId::new("anthropic-no-arguments").unwrap()]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallFinalized { arguments, .. } if arguments == "{}"
    )));

    let mut programmatic_tool = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-programmatic","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"tool_use",
            "id":"programmatic-call",
            "name":"read_file",
            "input":{},
            "caller":{"type":"code_execution_20260120","tool_id":"anthropic-programmatic-secret-canary"}
        }}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-programmatic-tool"),
        &[programmatic_tool.as_bytes().to_vec()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("anthropic-programmatic-secret-canary"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
    );

    let fragment = json!({"type":"content_block_delta","index":0,"delta":{
        "type":"input_json_delta","partial_json":"{\"path\":\"private-argument\"}"
    }});
    programmatic_tool.push_str(&anthropic_sse(vec![
        fragment.clone(),
        json!({"type":"content_block_stop","index":0}),
    ]));
    let tail = anthropic_sse(vec![
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    for invalid in [
        fragment,
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_use","id":"programmatic-call","name":"read_file","input":{}
        }}),
    ] {
        let body = format!("{programmatic_tool}{}{tail}", anthropic_sse(vec![invalid]));
        let events = record_rejected_output(&adapter, body);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
        );
        assert!(terminal(&events).models().is_none());
    }
    programmatic_tool.push_str(&tail);
    let mut preview = adapter
        .live_preview(&attempt("programmatic-preview"))
        .unwrap();
    let preview = preview
        .push(&[programmatic_tool.as_bytes().to_vec()])
        .unwrap();
    assert!(
        preview
            .iter()
            .all(|event| matches!(event, ProviderEvent::DiagnosticObserved { .. }))
    );
    let events = record_rejected_output(&adapter, programmatic_tool);
    assert!(
        matches!(terminal(&events).cause(), Some(ProviderTerminalCause::Failure(error))
        if error.class() == ProviderFailureClass::UnsupportedCapability)
    );
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.total_tokens(), Some(3));
    let models = terminal(&events).models().unwrap();
    assert_eq!(models.requested().as_str(), "anthropic-fixture-model-v1");
    assert_eq!(models.reported(), Some(models.requested()));
    assert!(events.iter().all(|event| matches!(
        event,
        ProviderEvent::DiagnosticObserved { .. }
            | ProviderEvent::UsageObserved { .. }
            | ProviderEvent::TransportEnded { .. }
            | ProviderEvent::Terminal { .. }
    )));
    let debug = format!("{events:?}");
    assert!(!debug.contains("anthropic-programmatic-secret-canary"));
    assert!(!debug.contains("private-argument"));

    let paused = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-paused","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"anthropic-pause-secret-canary"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"pause_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-pause-turn"),
        &[paused.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::UnsupportedCapability
    ));
    assert!(!format!("{events:?}").contains("anthropic-pause-secret-canary"));
    assert_eq!(only_usage(&events).total_tokens(), Some(4));

    let without_message_stop =
        complete.replace(&anthropic_sse(vec![json!({"type":"message_stop"})]), "");
    let events = adapter.normalize(
        &attempt("anthropic-provisional"),
        &[without_message_stop.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );

    for (attempt_id, body) in [
        (
            "anthropic-invalid-message-role",
            anthropic_sse(vec![
                json!({"type":"message_start","message":{"id":"msg-invalid-role","type":"message","role":"user","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
            ]),
        ),
        (
            "anthropic-mismatched-model",
            anthropic_sse(vec![
                json!({"type":"message_start","message":{"id":"msg-invalid-model","type":"message","role":"assistant","content":[],"model":"different-model","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
            ]),
        ),
        (
            "anthropic-nonempty-initial-tool-input",
            anthropic_sse(vec![
                json!({"type":"message_start","message":{"id":"msg-invalid-input","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"invalid-input-call","name":"read_file","input":{"path":"A"}}}),
            ]),
        ),
    ] {
        let events = adapter.normalize(
            &attempt(attempt_id),
            &[body.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
        assert!(!has_acceptance(&events));
    }
}

#[test]
fn anthropic_hidden_thinking_stays_private_during_tool_continuation_and_refusal() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let stream = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-thinking","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hidden-thinking-canary"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"hidden-signature-canary"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"thinking-call","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"A\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-thinking"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![ToolCallId::new("thinking-call").unwrap()]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::AssistantContinuation { .. }))
            .count(),
        1
    );
    let debug = format!("{events:?}");
    assert!(!debug.contains("hidden-thinking-canary"));
    assert!(!debug.contains("hidden-signature-canary"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::PublicReasoningDelta { .. }))
    );

    let refusal = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-refusal","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"anthropic-refusal-secret-canary"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"reason":"anthropic-stop-details-secret-canary"}}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-streaming-refusal"),
        &[refusal.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );
    assert!(!has_acceptance(&events));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantTextDelta { .. }))
    );
    let debug = format!("{events:?}");
    assert!(!debug.contains("anthropic-refusal-secret-canary"));
    assert!(!debug.contains("anthropic-stop-details-secret-canary"));

    let late_output_after_refusal = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-late-refusal","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"message_delta","delta":{"stop_reason":"refusal"}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"anthropic-late-refusal-secret-canary"}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-output-after-refusal"),
        &[late_output_after_refusal.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("anthropic-late-refusal-secret-canary"));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantItemStarted { .. }
            | ProviderEvent::AssistantTextDelta { .. }
            | ProviderEvent::AssistantItemFinalized { .. }
            | ProviderEvent::ToolCallStarted { .. }
            | ProviderEvent::ToolArgumentsDelta { .. }
            | ProviderEvent::ToolCallFinalized { .. }
    )));
}

#[test]
fn anthropic_serving_model_and_cache_usage_survive_rejected_tool_output() {
    let target = target("anthropic", "messages");
    let adapter = AnthropicMessagesAdapter::new(target.clone()).unwrap();
    let frames = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-other","type":"message","role":"assistant","content":[],"model":"served-canary","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"cache_read_input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"external-call","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-other"),
        &[frames.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_reported_model_mismatch(&events);
    let models = terminal(&events).models().unwrap();
    assert_eq!(models.requested(), target.model());
    assert_eq!(models.reported().unwrap().as_str(), "served-canary");
    assert_eq!(only_usage(&events).cached_input_tokens(), Some(1));
}

fn record_rejected_output(
    adapter: &dyn NativeProviderAdapter,
    stream: String,
) -> Vec<ProviderEvent> {
    use codepursuit_core::{AuthorizationDecision, RuntimeDriver, RuntimeStep, SessionState};
    use codepursuit_protocol::{ApprovalDecision, SessionId, TimestampSource, TurnId};
    use codepursuit_testkit::{
        DeterministicClock, DeterministicIds, FakeJournal, FakeToolPlanner, RecordingAuthorizer,
        ScriptedApproval,
    };

    let mut journal = FakeJournal::new(
        SessionState::new(SessionId::new("rejected").unwrap()),
        DeterministicClock::new(1_000, 1, TimestampSource::new("clock").unwrap()).unwrap(),
        DeterministicIds::new("journal").unwrap(),
    );
    let mut driver = RuntimeDriver::default();
    let mut ids = DeterministicIds::new("runtime").unwrap();
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
        .start_turn_step(&mut journal, &mut ids, TurnId::new("turn").unwrap(), "read")
        .unwrap()
    else {
        panic!("expected a provider request");
    };
    let events = adapter.normalize(
        &attempt_id,
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    driver
        .complete_provider_dispatch(
            &mut journal,
            &mut FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]),
            &mut RecordingAuthorizer::new(AuthorizationDecision::Denied),
            &mut ScriptedApproval::new(ApprovalDecision::Deny),
            &mut ids,
            attempt_id,
            Ok(events.clone()),
        )
        .unwrap();
    let saved = journal.projection().current_attempt().unwrap();
    assert_eq!(saved.terminal_detail(), Some(terminal(&events)));
    let observed_usage = events.iter().filter_map(|event| match event {
        ProviderEvent::UsageObserved { usage, .. } => Some(usage),
        _ => None,
    });
    assert!(saved.usage().iter().eq(observed_usage));
    assert!(saved.tool_calls().is_empty());
    assert!(saved.assistant_items().is_empty());
    events
}

#[test]
fn anthropic_rejected_output_keeps_usage_after_invalid_tool_arguments() {
    assert_anthropic_output_rejected(
        "tool_use",
        vec![
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"first","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"second","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"[]"}}),
            json!({"type":"content_block_stop","index":1}),
        ],
    );
}

#[test]
fn anthropic_rejected_output_keeps_usage_after_unsigned_thinking() {
    assert_anthropic_output_rejected(
        "end_turn",
        vec![
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"private"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"rejected answer"}}),
            json!({"type":"content_block_stop","index":1}),
        ],
    );
}

fn assert_anthropic_output_rejected(stop: &str, blocks: Vec<Value>) {
    let target = official_target("anthropic", "messages", "2023-06-01", "claude-sonnet-4-5");
    let adapter = AnthropicMessagesAdapter::new(target.clone()).unwrap();
    let reported = "claude-sonnet-4-5-20250929";
    let mut frames = vec![json!({"type":"message_start","message":{
        "id":"msg-rejected","type":"message","role":"assistant","content":[],"model":reported,
        "stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":3,"cache_read_input_tokens":1,"output_tokens":0}
    }})];
    frames.extend(blocks);
    frames.push(
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":2}}),
    );
    frames.push(json!({"type":"message_stop"}));
    let events = record_rejected_output(&adapter, anthropic_sse(frames));
    let Some(ProviderTerminalCause::Failure(error)) = terminal(&events).cause() else {
        panic!("invalid content must fail the whole proposal");
    };
    assert_eq!(error.class(), ProviderFailureClass::UnsupportedCapability);
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.cached_input_tokens(), Some(1));
    assert_eq!(usage.total_tokens(), Some(6));
    let models = terminal(&events).models().unwrap();
    assert_eq!(models.requested(), target.model());
    assert_eq!(models.reported().unwrap().as_str(), reported);
    assert!(matches!(events.as_slice(), [
        ProviderEvent::UsageObserved { .. },
        ProviderEvent::DiagnosticObserved { diagnostic, .. },
        ProviderEvent::TransportEnded { .. },
        ProviderEvent::Terminal { .. },
    ] if diagnostic.event_type() == "anthropic_native_protocol_rejected"));
}

#[test]
fn anthropic_usage_preserves_creation_missing_zero_and_latest_snapshot() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    for (name, start_usage, snapshots, final_usage, creation, input) in [
        (
            "missing",
            json!({"input_tokens":17,"cache_read_input_tokens":4,"output_tokens":0}),
            vec![],
            json!({"output_tokens":8}),
            None,
            21,
        ),
        (
            "explicit zero survives null",
            json!({"input_tokens":17,"cache_creation_input_tokens":0,"cache_read_input_tokens":4,"output_tokens":0}),
            vec![],
            json!({"cache_creation_input_tokens":null,"output_tokens":8}),
            Some(0),
            21,
        ),
        (
            "zero introduced by delta",
            json!({"input_tokens":17,"cache_read_input_tokens":4,"output_tokens":0}),
            vec![],
            json!({"cache_creation_input_tokens":0,"output_tokens":8}),
            Some(0),
            21,
        ),
        (
            "replacement survives missing and null",
            json!({"input_tokens":11,"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":0}),
            vec![
                json!({"input_tokens":17,"cache_creation_input_tokens":2,"cache_read_input_tokens":4}),
                json!({"output_tokens":7}),
            ],
            json!({"cache_creation_input_tokens":null,"output_tokens":8}),
            Some(2),
            23,
        ),
        (
            "zero replaces earlier creation",
            json!({"input_tokens":17,"cache_creation_input_tokens":3,"cache_read_input_tokens":4,"output_tokens":0}),
            vec![],
            json!({"cache_creation_input_tokens":0,"output_tokens":8}),
            Some(0),
            21,
        ),
    ] {
        let mut frames = vec![
            json!({"type":"message_start","message":{"id":"msg-usage","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":start_usage}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
            json!({"type":"content_block_stop","index":0}),
        ];
        frames.extend(snapshots.into_iter().map(
            |usage| json!({"type":"message_delta","delta":{"stop_reason":null},"usage":usage}),
        ));
        frames.push(
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":final_usage}),
        );
        frames.push(json!({"type":"message_stop"}));

        let stream = anthropic_sse(frames);
        let events = adapter.normalize(
            &attempt("anthropic-cache-creation-usage"),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Completed,
            "{name}"
        );
        let usage = only_usage(&events);
        assert_eq!(usage.cache_creation_input_tokens(), creation, "{name}");
        assert_eq!(usage.cached_input_tokens(), Some(4), "{name}");
        assert_eq!(usage.input_tokens(), Some(input), "{name}");
        assert_eq!(usage.output_tokens(), Some(8), "{name}");
        assert_eq!(usage.total_tokens(), Some(input + 8), "{name}");
    }
}

#[test]
fn anthropic_usage_rejects_cache_counter_overflow() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let stream = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-overflow","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":u64::MAX,"cache_creation_input_tokens":1,"output_tokens":0}}}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}),
        json!({"type":"message_stop"}),
    ]);
    let events = adapter.normalize(
        &attempt("anthropic-cache-creation-overflow"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::UsageObserved { .. } | ProviderEvent::AssistantProposalAccepted { .. }
    )));
}

#[test]
fn gemini_usage_combines_tool_prompt_and_thoughts_without_double_counting_cache() {
    let events = gemini_usage_events(
        json!({
            "promptTokenCount":100,
            "toolUsePromptTokenCount":20,
            "candidatesTokenCount":7,
            "thoughtsTokenCount":30,
            "cachedContentTokenCount":40,
            "totalTokenCount":157
        }),
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.input_tokens(), Some(120));
    assert_eq!(usage.output_tokens(), Some(37));
    assert_eq!(usage.cached_input_tokens(), Some(40));
    assert_eq!(usage.cache_creation_input_tokens(), None);
    assert_eq!(usage.reasoning_tokens(), Some(30));
    assert_eq!(usage.total_tokens(), Some(157));
}

#[test]
fn gemini_usage_uses_final_stream_snapshot_without_adding_snapshots() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let stream = gemini_sse(vec![
        json!({
            "responseId":"gemini-usage-stream",
            "modelVersion":"gemini-fixture-model-v1",
            "candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"answer"}]}}],
            "usageMetadata":{
                "promptTokenCount":271,
                "toolUsePromptTokenCount":200,
                "candidatesTokenCount":130,
                "thoughtsTokenCount":158,
                "cachedContentTokenCount":100
            }
        }),
        json!({
            "responseId":"gemini-usage-stream",
            "modelVersion":"gemini-fixture-model-v1",
            "candidates":[{"index":0,"finishReason":"STOP"}],
            "usageMetadata":{
                "promptTokenCount":271,
                "toolUsePromptTokenCount":480,
                "candidatesTokenCount":130,
                "thoughtsTokenCount":158,
                "cachedContentTokenCount":100,
                "totalTokenCount":1039
            }
        }),
    ]);
    let events = adapter.normalize(
        &attempt("gemini-usage-stream"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.input_tokens(), Some(751));
    assert_eq!(usage.output_tokens(), Some(288));
    assert_eq!(usage.cached_input_tokens(), Some(100));
    assert_eq!(usage.reasoning_tokens(), Some(158));
    assert_eq!(usage.total_tokens(), Some(1039));
}

#[test]
fn gemini_usage_includes_thoughts_when_total_is_missing() {
    let events = gemini_usage_events(
        json!({
            "promptTokenCount":100,
            "candidatesTokenCount":7,
            "thoughtsTokenCount":30
        }),
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.input_tokens(), Some(100));
    assert_eq!(usage.output_tokens(), Some(37));
    assert_eq!(usage.cached_input_tokens(), None);
    assert_eq!(usage.reasoning_tokens(), Some(30));
    assert_eq!(usage.total_tokens(), None);
}

#[test]
fn gemini_usage_keeps_ordinary_counts_without_optional_fields() {
    let events = gemini_usage_events(
        json!({"promptTokenCount":100,"candidatesTokenCount":7,"totalTokenCount":107}),
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Final);
    assert_eq!(usage.input_tokens(), Some(100));
    assert_eq!(usage.output_tokens(), Some(7));
    assert_eq!(usage.cached_input_tokens(), None);
    assert_eq!(usage.reasoning_tokens(), None);
    assert_eq!(usage.total_tokens(), Some(107));
}

#[test]
fn gemini_usage_keeps_missing_base_counts_unknown() {
    for (name, metadata, input, output, cached, reasoning, total) in [
        (
            "missing prompt",
            json!({
                "toolUsePromptTokenCount":20,
                "candidatesTokenCount":7,
                "thoughtsTokenCount":30,
                "cachedContentTokenCount":40,
                "totalTokenCount":157
            }),
            None,
            Some(37),
            Some(40),
            Some(30),
            Some(157),
        ),
        (
            "missing candidates",
            json!({
                "promptTokenCount":100,
                "toolUsePromptTokenCount":20,
                "thoughtsTokenCount":30,
                "cachedContentTokenCount":40,
                "totalTokenCount":157
            }),
            Some(120),
            None,
            Some(40),
            Some(30),
            Some(157),
        ),
        (
            "total only",
            json!({"totalTokenCount":157}),
            None,
            None,
            None,
            None,
            Some(157),
        ),
    ] {
        let events = gemini_usage_events(metadata, NativeTransportEnd::CleanEof);
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Completed,
            "{name}"
        );
        let usage = only_usage(&events);
        assert_eq!(usage.source(), UsageSource::ProviderReported, "{name}");
        assert_eq!(usage.finality(), UsageFinality::Final, "{name}");
        assert_eq!(usage.input_tokens(), input, "{name}");
        assert_eq!(usage.output_tokens(), output, "{name}");
        assert_eq!(usage.cached_input_tokens(), cached, "{name}");
        assert_eq!(usage.reasoning_tokens(), reasoning, "{name}");
        assert_eq!(usage.total_tokens(), total, "{name}");
    }
}

#[test]
fn gemini_usage_stays_provisional_without_clean_transport_end() {
    let events = gemini_usage_events(
        json!({
            "promptTokenCount":100,
            "toolUsePromptTokenCount":20,
            "candidatesTokenCount":7,
            "thoughtsTokenCount":30,
            "cachedContentTokenCount":40,
            "totalTokenCount":157
        }),
        NativeTransportEnd::IoError,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.finality(), UsageFinality::Provisional);
    assert_eq!(usage.input_tokens(), Some(120));
    assert_eq!(usage.output_tokens(), Some(37));
    assert_eq!(usage.cached_input_tokens(), Some(40));
    assert_eq!(usage.reasoning_tokens(), Some(30));
    assert_eq!(usage.total_tokens(), Some(157));
}

#[test]
fn gemini_usage_rejects_counter_overflow_like_inconsistent_counts() {
    let inconsistent = gemini_usage_events(
        json!({"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":4}),
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&inconsistent).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(inconsistent.iter().any(|event| matches!(
        event,
        ProviderEvent::DiagnosticObserved { diagnostic, .. }
            if diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
    )));

    // These integers are accepted by the JSON normalizer; Google defines the
    // corresponding Gemini fields as int32, so this exercises the parser boundary.
    for (name, metadata) in [
        (
            "input",
            json!({"promptTokenCount":u64::MAX,"toolUsePromptTokenCount":1}),
        ),
        (
            "output",
            json!({"candidatesTokenCount":u64::MAX,"thoughtsTokenCount":1}),
        ),
    ] {
        let events = gemini_usage_events(metadata, NativeTransportEnd::CleanEof);
        assert_eq!(events, inconsistent, "{name} addition overflow");
    }
}

#[test]
fn gemini_sse_preserves_global_tool_identity() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let stream = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[
            {"functionCall":{"id":"gemini-a","name":"read_file","args":{"path":"A"}}},
            {"functionCall":{"id":"gemini-b","name":"read_file","args":{"path":"B"}}}
        ]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}
    }));
    let events = adapter.normalize(
        &attempt("gemini-sse-explicit-tools"),
        &split_inside(&stream, "gemini-b"),
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![
            ToolCallId::new("gemini-a").unwrap(),
            ToolCallId::new("gemini-b").unwrap()
        ]
    );

    let stream = gemini_sse(vec![
        json!({"responseId":"response-sse","candidates":[{"index":0,"content":{"parts":[{"functionCall":{"name":"read_file","args":{"path":"A"}}}]}}]}),
        json!({"responseId":"response-sse","candidates":[{"index":0,"content":{"parts":[{"functionCall":{"name":"read_file","args":{"path":"B"}}}]},"finishReason":"STOP"}]}),
    ]);
    let events = adapter.normalize(
        &attempt("gemini-sse-tools"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    let tool_ids = accepted_tool_ids(&events);
    assert_eq!(tool_ids.len(), 2);
    assert_ne!(tool_ids[0], tool_ids[1]);

    let no_arguments = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[
            {"functionCall":{"id":"gemini-no-args","name":"get_status"}}
        ]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-no-arguments"),
        &[no_arguments.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![ToolCallId::new("gemini-no-args").unwrap()]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallFinalized { arguments, .. } if arguments == "{}"
    )));

    for (attempt_id, invalid) in [
        (
            "gemini-response-id-type",
            json!({"responseId":7,"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"identity-type-canary"}]},"finishReason":"STOP"}]}),
        ),
        (
            "gemini-candidate-index-type",
            json!({"candidates":[{"index":"zero","content":{"role":"model","parts":[{"text":"index-type-canary"}]},"finishReason":"STOP"}]}),
        ),
        (
            "gemini-candidate-user-role",
            json!({"candidates":[{"index":0,"content":{"role":"user","parts":[{"functionCall":{"id":"user-role-call","name":"read_file","args":{}}}]},"finishReason":"STOP"}]}),
        ),
    ] {
        let events = adapter.normalize(
            &attempt(attempt_id),
            &[gemini_single_sse(invalid).into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
        assert!(!has_acceptance(&events));
        assert!(!format!("{events:?}").contains("-canary"));
    }

    let missing_response_id = format!(
        "data: {}\n\n",
        json!({
            "candidates":[{"index":0,"content":{"role":"model","parts":[{
                "functionCall":{"id":"missing-response-id-call","name":"read_file","args":{}}
            }]},"finishReason":"STOP"}]
        })
    );
    let events = adapter.normalize(
        &attempt("gemini-missing-response-id"),
        &[missing_response_id.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));

    let malformed_terminal = gemini_sse(vec![
        json!({"responseId":"gemini-malformed-terminal","candidates":[{"index":0,"content":{"role":"model","parts":[{"functionCall":{"id":"malformed-terminal-call","name":"read_file","args":{}}}]}}]}),
        json!({"responseId":"gemini-malformed-terminal","candidates":[{"index":0,"content":{"role":"model","parts":{}},"finishReason":"STOP"}]}),
    ]);
    let events = adapter.normalize(
        &attempt("gemini-malformed-terminal-parts"),
        &[malformed_terminal.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
}

#[test]
fn gemini_opaque_signature_unknown_part_and_nonclean_stop_never_form_success() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let signature = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[{
            "functionCall":{"id":"signed-call","name":"read_file","args":{"path":"A"}},
            "thoughtSignature":"b3BhcXVlLXNpZ25hdHVyZQ=="
        }]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-signature"),
        &[signature.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![ToolCallId::new("signed-call").unwrap()]
    );
    assert!(!format!("{events:?}").contains("b3BhcXVlLXNpZ25hdHVyZQ=="));

    let unknown = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[{"futureSemantic":{"value":1},"thoughtSignature":"Y2FuYXJ5"}]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-unknown"),
        &[unknown.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );

    let complete = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[{"text":"not durable yet"}]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-nonclean-stop"),
        &[complete.into_bytes()],
        NativeTransportEnd::IoError,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );

    let late_safety = gemini_sse(vec![
        json!({
            "responseId":"gemini-late-safety",
            "candidates":[{"index":0,"content":{"parts":[
                {"text":"gemini-late-safety-secret-canary"}
            ]}}]
        }),
        json!({
            "responseId":"gemini-late-safety",
            "candidates":[{"index":0,"content":{"parts":[]},"finishReason":"SAFETY"}]
        }),
    ]);
    let events = adapter.normalize(
        &attempt("gemini-late-safety"),
        &[late_safety.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("gemini-late-safety-secret-canary"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantTextDelta { .. }))
    );

    let signed_text_with_unsigned_call = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[
            {
                "text":"visible signed preface",
                "thoughtSignature":"Z2VtaW5pLW1peGVkLXNpZ25hdHVyZQ=="
            },
            {"functionCall":{"id":"gemini-unsigned-call","name":"read_file","args":{"path":"A"}}}
        ]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-signed-text-unsigned-call"),
        &[signed_text_with_unsigned_call.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert_eq!(
        accepted_tool_ids(&events),
        vec![ToolCallId::new("gemini-unsigned-call").unwrap()]
    );
    let debug = format!("{events:?}");
    assert!(debug.contains("visible signed preface"));
    assert!(!debug.contains("Z2VtaW5pLW1peGVkLXNpZ25hdHVyZQ=="));

    let hidden_thought = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[
            {"text":"gemini-hidden-thought-secret-canary","thought":true},
            {"text":"visible final text"}
        ]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-hidden-thought"),
        &[hidden_thought.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    let debug = format!("{events:?}");
    assert!(debug.contains("visible final text"));
    assert!(!debug.contains("gemini-hidden-thought-secret-canary"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::PublicReasoningDelta { .. }))
    );

    for (finish_reason, expected_outcome, expected_class) in [
        (
            "MAX_TOKENS",
            codepursuit_core::ModelAttemptOutcome::Incomplete,
            None,
        ),
        (
            "MALFORMED_FUNCTION_CALL",
            codepursuit_core::ModelAttemptOutcome::Failed,
            Some(ProviderFailureClass::InvalidRequest),
        ),
        (
            "OTHER",
            codepursuit_core::ModelAttemptOutcome::Failed,
            Some(ProviderFailureClass::ProviderError),
        ),
    ] {
        let body = gemini_single_sse(json!({
            "candidates":[{"index":0,"content":{"parts":[]},"finishReason":finish_reason}]
        }));
        let events = adapter.normalize(
            &attempt("gemini-explicit-non-success"),
            &[body.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            expected_outcome,
            "{finish_reason}"
        );
        assert!(!has_acceptance(&events), "{finish_reason}");
        if let Some(expected_class) = expected_class {
            assert!(matches!(
                terminal(&events).cause(),
                Some(ProviderTerminalCause::Failure(error))
                    if error.class() == expected_class
            ));
        }
    }

    let blocked_without_candidates = gemini_single_sse(json!({
        "promptFeedback":{"blockReason":"SAFETY"}
    }));
    let events = adapter.normalize(
        &attempt("gemini-blocked-without-candidates"),
        &[blocked_without_candidates.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );
    assert!(!has_acceptance(&events));

    let contradictory_prompt_block = gemini_single_sse(json!({
        "promptFeedback":{"blockReason":"SAFETY"},
        "candidates":[{"index":0,"content":{"parts":[
            {"text":"gemini-prompt-contradiction-secret-canary"}
        ]},"finishReason":"STOP"}]
    }));
    let events = adapter.normalize(
        &attempt("gemini-prompt-block-with-candidate"),
        &[contradictory_prompt_block.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("gemini-prompt-contradiction-secret-canary"));

    let safety_rating_block = gemini_single_sse(json!({
        "candidates":[{
            "index":0,
            "content":{"parts":[{"text":"gemini-rating-block-secret-canary"}]},
            "finishReason":"STOP",
            "safetyRatings":[{"category":"HARM_CATEGORY_DANGEROUS_CONTENT","probability":"HIGH","blocked":true}]
        }]
    }));
    let events = adapter.normalize(
        &attempt("gemini-safety-rating-blocked"),
        &[safety_rating_block.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("gemini-rating-block-secret-canary"));
}

#[test]
fn gemini_contradictory_part_union_cannot_be_accepted_or_carried() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let events = adapter.normalize(
        &attempt("gemini-contradictory-part"),
        &[gemini_single_sse(json!({
            "candidates":[{"index":0,"content":{"role":"model","parts":[{
                "text":"unsupported-union-canary",
                "inlineData":{"mimeType":"text/plain","data":"Y2Fubm90LXJl"}
            }]},"finishReason":"STOP"}]
        }))
        .into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantContinuation { .. } | ProviderEvent::ToolCallStarted { .. }
    )));
    assert!(!format!("{events:?}").contains("unsupported-union-canary"));
}

#[test]
fn unknown_native_semantics_default_to_rejected_but_static_optional_telemetry_is_ignored() {
    let openai = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let mut values = vec![
        json!({"type":"response.created","response":{"id":"resp-unknown","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-unknown","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"msg-unknown","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"future_optional_event","required":false}),
        json!({"type":"response.output_text.delta","item_id":"msg-unknown","output_index":0,"content_index":0,"delta":"unsafe"}),
        json!({"type":"response.output_text.done","item_id":"msg-unknown","output_index":0,"content_index":0,"text":"unsafe"}),
        json!({"type":"response.content_part.done","item_id":"msg-unknown","output_index":0,"content_index":0,"part":{"type":"output_text","text":"unsafe","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg-unknown","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"unsafe"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-unknown","object":"response","status":"completed","output":[{"id":"msg-unknown","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"unsafe"}]}]}}),
    ];
    let events = openai.normalize(
        &attempt("openai-unknown"),
        &[openai_sse(values.clone()).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::DiagnosticObserved { diagnostic, .. }
            if diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
                && diagnostic.event_type() == "future_optional_event"
    )));

    values[3] = json!({
        "type":"response.output_text.annotation.added",
        "item_id":"msg-unknown",
        "output_index":0,
        "content_index":0,
        "annotation_index":0,
        "annotation":{"type":"url_citation"}
    });
    let events = openai.normalize(
        &attempt("openai-known-optional"),
        &[openai_sse(values).into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::DiagnosticObserved { diagnostic, .. }
            if diagnostic.disposition() == ProviderDiagnosticDisposition::IgnoredOptional
    )));

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let events = anthropic
        .normalize(
            &attempt("anthropic-unknown"),
            &[anthropic_sse(vec![
                json!({"type":"message_start","message":{"id":"msg-u","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                json!({"type":"future_semantic_event","required":false}),
            ])
            .into_bytes()],
            NativeTransportEnd::CleanEof,
        );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
}

#[test]
fn malformed_or_incomplete_native_input_returns_typed_terminal_and_no_proposal() {
    let cases: Vec<Box<dyn NativeProviderAdapter>> = vec![
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
    ];
    let bodies = [
        b"data: {invalid}\n\n".to_vec(),
        b"event: message_start\ndata: {invalid}\n\n".to_vec(),
        b"data: {\"candidates\":[\n\n".to_vec(),
    ];
    for (index, (adapter, body)) in cases.into_iter().zip(bodies).enumerate() {
        let events = adapter.normalize(
            &attempt(&format!("malformed-{index}")),
            &[body],
            NativeTransportEnd::CleanEof,
        );
        assert!(!has_acceptance(&events));
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Failed
        );
    }

    let mut openai_trailing_frame = openai_text("resp-trailing", "msg-trailing", "complete");
    openai_trailing_frame.push_str("data: {\"type\":\"future.trailing\"}");
    let openai = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let events = openai.normalize(
        &attempt("openai-trailing-frame"),
        &[openai_trailing_frame.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );

    let mut anthropic_trailing_frame = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-trailing","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"complete"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]);
    anthropic_trailing_frame.push_str("event: future_event\ndata: {\"type\":\"future_event\"}");
    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let events = anthropic.normalize(
        &attempt("anthropic-trailing-frame"),
        &[anthropic_trailing_frame.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );

    let incomplete = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-incomplete","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"item-incomplete","type":"function_call","call_id":"call-incomplete","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"item-incomplete","output_index":0,"delta":"{"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"item-incomplete","type":"function_call","call_id":"call-incomplete","name":"read_file","arguments":"{","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp-incomplete","object":"response","status":"completed"}}),
    ]);
    let events = openai.normalize(
        &attempt("openai-incomplete-arguments"),
        &[incomplete.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
}

fn response_non_success_events(
    kind: &str,
    status: &str,
    usage: Option<Value>,
) -> Vec<ProviderEvent> {
    let adapter = OpenAiResponsesAdapter::new(target(kind, "responses")).unwrap();
    let mut response = json!({
        "id":"resp-terminal", "object":"response", "status":status,
        "output":[],
        "incomplete_details": if status == "incomplete" { json!({"reason":"max_output_tokens"}) } else { Value::Null },
        "error": if status == "failed" { json!({"code":"server_error","message":"synthetic provider failure"}) } else { Value::Null }
    });
    if let Some(usage) = usage {
        response["usage"] = usage;
    }
    let stream = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-terminal","object":"response","status":"in_progress"}}),
        json!({"type":format!("response.{status}"),"response":response}),
    ]);
    adapter.normalize(
        &attempt(&format!("{kind}-{status}-terminal-usage")),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    )
}

fn assert_response_non_success_usage(
    kind: &str,
    status: &str,
    expected: codepursuit_core::ModelAttemptOutcome,
) {
    let events = response_non_success_events(
        kind,
        status,
        Some(json!({"input_tokens":3,"output_tokens":2,"total_tokens":5})),
    );
    assert_eq!(terminal(&events).outcome(), expected);
    assert!(!has_acceptance(&events));
    let usage = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage.len(), 1, "{kind} {status} must report usage once");
    assert_eq!(usage[0].source(), UsageSource::ProviderReported);
    assert_eq!(usage[0].finality(), UsageFinality::Final);
    assert_eq!(usage[0].input_tokens(), Some(3));
    assert_eq!(usage[0].output_tokens(), Some(2));
    assert_eq!(usage[0].total_tokens(), Some(5));
    assert_eq!(usage[0].cached_input_tokens(), None);
    assert_eq!(usage[0].cache_creation_input_tokens(), None);
    assert_eq!(usage[0].reasoning_tokens(), None);
    if status == "incomplete" {
        assert!(matches!(
            terminal(&events).cause(),
            Some(ProviderTerminalCause::Incomplete(reason))
                if reason.as_str().contains("output limit")
        ));
    }
}

#[test]
fn anthropic_truncated_tool_preserves_stop_reason_and_final_usage() {
    let adapter = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    for (stop, expected) in [
        ("max_tokens", "output limit"),
        ("model_context_window_exceeded", "context window"),
    ] {
        let stream = anthropic_sse(vec![
            json!({"type":"message_start","message":{"id":"msg-limit","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"partial-call","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"partial-secret-canary"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ]);
        let events = adapter.normalize(
            &attempt(stop),
            &[stream.into_bytes()],
            NativeTransportEnd::CleanEof,
        );
        assert!(!has_acceptance(&events));
        assert!(!format!("{events:?}").contains("partial-secret-canary"));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::ToolCallFinalized { .. }))
        );
        let Some(ProviderTerminalCause::Incomplete(reason)) = terminal(&events).cause() else {
            panic!("{stop} must leave the tool incomplete");
        };
        assert!(reason.as_str().contains(expected), "{stop}: {reason:?}");
        let usage = only_usage(&events);
        assert_eq!(usage.source(), UsageSource::ProviderReported);
        assert_eq!(usage.finality(), UsageFinality::Final);
        assert_eq!(usage.input_tokens(), Some(3));
        assert_eq!(usage.output_tokens(), Some(2));
        assert_eq!(usage.total_tokens(), Some(5));
    }
}

#[test]
fn anthropic_rejected_output_keeps_refusal_after_oversized_tool() {
    let events = anthropic_after_oversized_tool(vec![
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Refusal(_))
    ));
    assert_eq!(only_usage(&events).finality(), UsageFinality::Final);
    assert_eq!(only_usage(&events).total_tokens(), Some(5));
}

#[test]
fn anthropic_rejected_output_keeps_stream_error_after_oversized_tool() {
    let events = anthropic_after_oversized_tool(vec![
        json!({"type":"error","error":{"type":"overloaded_error"}}),
    ]);
    assert!(
        matches!(terminal(&events).cause(), Some(ProviderTerminalCause::Failure(error))
        if error.class() == ProviderFailureClass::Overload)
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
    );
}

#[test]
fn anthropic_rejected_output_keeps_abnormal_eof_after_oversized_tool() {
    let events = anthropic_after_oversized_tool(vec![
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::AbnormalEof)
    ));
    assert_eq!(only_usage(&events).finality(), UsageFinality::Final);
    assert_eq!(only_usage(&events).total_tokens(), Some(5));
}

fn anthropic_after_oversized_tool(tail: Vec<Value>) -> Vec<ProviderEvent> {
    let target = target("anthropic", "messages");
    let adapter = AnthropicMessagesAdapter::new(target.clone()).unwrap();
    let mut frames = vec![
        json!({"type":"message_start","message":{"id":"msg-partial","type":"message","role":"assistant","content":[],"model":target.model().as_str(),"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"half","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"x".repeat(65_537)}}),
    ];
    frames.extend(tail);
    let events = record_rejected_output(&adapter, anthropic_sse(frames));
    let models = terminal(&events).models().unwrap();
    assert_eq!(models.requested(), target.model());
    assert_eq!(models.reported(), Some(target.model()));
    assert!(events.iter().all(|event| matches!(
        event,
        ProviderEvent::UsageObserved { .. }
            | ProviderEvent::TransportEnded { .. }
            | ProviderEvent::Terminal { .. }
    )));
    events
}

#[test]
fn chat_rejected_output_keeps_usage_after_a_refusal() {
    let events = chat_after_oversized_tool(Some("content_filter"));
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Refusal(_))
    ));
    assert_eq!(only_usage(&events).finality(), UsageFinality::Final);
}

#[test]
fn chat_rejected_output_keeps_usage_after_overload() {
    let events = chat_after_oversized_tool(Some("insufficient_system_resource"));
    assert!(
        matches!(terminal(&events).cause(), Some(ProviderTerminalCause::Failure(error))
        if error.class() == ProviderFailureClass::Overload)
    );
    assert_eq!(only_usage(&events).finality(), UsageFinality::Final);
}

#[test]
fn chat_rejected_output_keeps_provisional_usage_on_stream_error() {
    let events = chat_after_oversized_tool(None);
    assert!(
        matches!(terminal(&events).cause(), Some(ProviderTerminalCause::Failure(error))
        if error.class() == ProviderFailureClass::QuotaOrBilling)
    );
    assert_eq!(only_usage(&events).finality(), UsageFinality::Provisional);
}

fn chat_after_oversized_tool(finish_reason: Option<&str>) -> Vec<ProviderEvent> {
    let target = target("deepseek", "chat_completions");
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::DeepSeek).unwrap();
    let model = target.model().as_str();
    let partial = json!({"id":"chat","model":model,"choices":[{"index":0,"delta":{
        "reasoning_content":"private",
        "tool_calls":[{"index":0,"id":"half","type":"function",
            "function":{"name":"read_file","arguments":"x".repeat(65_537)}}]
    }}]});
    let usage = json!({"id":"chat","model":model,"choices":[],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}});
    let stream = if let Some(reason) = finish_reason {
        let finish = json!({"id":"chat","model":model,
            "choices":[{"index":0,"delta":{},"finish_reason":reason}]});
        format!("data: {partial}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
    } else {
        let error = json!({"error":{"code":"insufficient_quota"}});
        format!("data: {partial}\n\ndata: {usage}\n\ndata: {error}\n\n")
    };
    let events = record_rejected_output(&adapter, stream);
    let models = terminal(&events).models().unwrap();
    assert_eq!(models.requested(), target.model());
    assert_eq!(models.reported(), Some(target.model()));
    let usage = only_usage(&events);
    assert_eq!(usage.source(), UsageSource::ProviderReported);
    assert_eq!(usage.total_tokens(), Some(5));
    assert!(matches!(
        events.as_slice(),
        [
            ProviderEvent::UsageObserved { .. },
            ProviderEvent::TransportEnded { .. },
            ProviderEvent::Terminal { .. },
        ]
    ));
    events
}

#[test]
fn gemini_rejected_output_keeps_failure_and_usage_after_oversized_tool() {
    let target = target("gemini", "generate_content");
    let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
    let stream = gemini_single_sse(json!({
        "modelVersion":target.model().as_str(),
        "candidates":[{"index":0, "content":{"role":"model","parts":[
            {"functionCall":{"id":"gemini-a","name":"read_file","args":{"path":"x".repeat(65_537)}}}
        ]},"finishReason":"MALFORMED_FUNCTION_CALL"}],
        "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}
    }));
    let events = record_rejected_output(&adapter, stream);
    assert!(matches!(terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::InvalidRequest
    ));
    assert_eq!(
        terminal(&events).models().unwrap().reported(),
        Some(target.model())
    );
    assert_eq!(only_usage(&events).total_tokens(), Some(5));
    assert_eq!(only_usage(&events).finality(), UsageFinality::Final);
}

#[test]
fn gemini_output_limit_discards_tool_arguments_before_core_validation() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let stream = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[
            {"text":"visible report"},
            {"functionCall":{"name":"read_file","args":{"path":"x".repeat(65537)}}}
        ]},"finishReason":"MAX_TOKENS"}],
        "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}
    }));
    let events = adapter.normalize(
        &attempt("gemini-truncated-tool"),
        &[stream.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );
    assert!(!has_acceptance(&events));
    assert_eq!(only_usage(&events).total_tokens(), Some(5));
    assert!(events.iter().any(|event| matches!(event, ProviderEvent::AssistantTextDelta { fragment, .. } if fragment == "visible report")));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallStarted { .. }
            | ProviderEvent::ToolArgumentsDelta { .. }
            | ProviderEvent::ToolCallFinalized { .. }
    )));
}

#[test]
fn gemini_stream_input_token_overflow_is_classified_without_echoing_the_error() {
    let adapter = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let error = json!({"error":{
        "code":400,
        "status":"INVALID_ARGUMENT",
        "message":"The input token count (210000) exceeds the maximum number of tokens allowed (200000). gemini-error-canary"
    }});
    let events = adapter.normalize(
        &attempt("gemini-input-overflow"),
        &[format!("data: {error}\n\n").into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    let Some(ProviderTerminalCause::Failure(error)) = terminal(&events).cause() else {
        panic!("expected a classified Gemini request failure");
    };
    assert_eq!(error.class(), ProviderFailureClass::InvalidRequest);
    assert_eq!(error.code(), "context_length_exceeded");
    assert!(error.retry_advice().is_none());
    assert!(!format!("{events:?}").contains("gemini-error-canary"));
}

#[test]
fn responses_non_success_openai_failed_usage() {
    assert_response_non_success_usage(
        "openai",
        "failed",
        codepursuit_core::ModelAttemptOutcome::Failed,
    );
}

#[test]
fn responses_non_success_openai_incomplete_usage() {
    assert_response_non_success_usage(
        "openai",
        "incomplete",
        codepursuit_core::ModelAttemptOutcome::Incomplete,
    );
}

#[test]
fn responses_non_success_deepseek_failed_usage() {
    assert_response_non_success_usage(
        "deepseek",
        "failed",
        codepursuit_core::ModelAttemptOutcome::Failed,
    );
}

#[test]
fn responses_non_success_deepseek_incomplete_usage() {
    assert_response_non_success_usage(
        "deepseek",
        "incomplete",
        codepursuit_core::ModelAttemptOutcome::Incomplete,
    );
}

#[test]
fn responses_non_success_missing_usage_stays_unknown() {
    for (status, expected) in [
        ("failed", codepursuit_core::ModelAttemptOutcome::Failed),
        (
            "incomplete",
            codepursuit_core::ModelAttemptOutcome::Incomplete,
        ),
    ] {
        let events = response_non_success_events("openai", status, None);
        assert_eq!(terminal(&events).outcome(), expected);
        assert!(!has_acceptance(&events));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
        );

        let events = response_non_success_events(
            "openai",
            status,
            Some(json!({"input_tokens":3,"output_tokens":2})),
        );
        assert_eq!(terminal(&events).outcome(), expected);
        assert!(!has_acceptance(&events));
        let usage = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::UsageObserved { usage, .. } => Some(usage),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            usage.len(),
            1,
            "{status} partial usage must be reported once"
        );
        assert_eq!(usage[0].source(), UsageSource::ProviderReported);
        assert_eq!(usage[0].finality(), UsageFinality::Final);
        assert_eq!(usage[0].input_tokens(), Some(3));
        assert_eq!(usage[0].output_tokens(), Some(2));
        assert_eq!(usage[0].total_tokens(), None);
    }
}

#[test]
fn responses_non_success_untrusted_terminals_do_not_report_usage() {
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    for status in ["failed", "incomplete"] {
        for invalid in ["identity", "status", "sequence"] {
            let mut response = json!({
                "id":"resp-terminal", "object":"response", "status":status,
                "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
            });
            match invalid {
                "identity" => response["id"] = json!("different-response"),
                "status" => response["status"] = json!("completed"),
                _ => {}
            }
            let mut stream = openai_sse(vec![
                json!({"type":"response.created","response":{"id":"resp-terminal","object":"response","status":"in_progress"}}),
                json!({"type":format!("response.{status}"),"response":response}),
            ]);
            if invalid == "sequence" {
                assert!(stream.contains("\"sequence_number\":1"));
                stream = stream.replacen("\"sequence_number\":1", "\"sequence_number\":0", 1);
            }
            let events = adapter.normalize(
                &attempt(&format!("{status}-untrusted-{invalid}")),
                &[stream.into_bytes()],
                NativeTransportEnd::CleanEof,
            );
            assert_eq!(
                terminal(&events).outcome(),
                codepursuit_core::ModelAttemptOutcome::Failed
            );
            assert!(!has_acceptance(&events));
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::UsageObserved { .. })),
                "{status} {invalid}"
            );
            assert!(events.iter().any(|event| matches!(event, ProviderEvent::DiagnosticObserved { diagnostic, .. } if diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe)));
        }
    }
}

#[test]
fn explicit_failure_refusal_abnormal_eof_and_usage_finality_remain_distinct_and_redacted() {
    let openai = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let mut failed = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-fail","object":"response","status":"in_progress"}}),
        json!({"type":"response.failed","response":{"id":"resp-fail","object":"response","status":"failed","error":{"code":"rate_limit","message":"secret-error-canary"}}}),
    ]);
    failed.push_str("data: [DONE]\n\n");
    let events = openai.normalize(
        &attempt("openai-failed"),
        &[failed.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::RateLimit
    ));
    assert!(!format!("{events:?}").contains("secret-error-canary"));

    let mut incomplete_text = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-authoritative-incomplete","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"incomplete-message","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"incomplete-message","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"incomplete-message","output_index":0,"content_index":0,"delta":"openai-incomplete-text-secret-canary"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"incomplete-message","type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"openai-incomplete-text-secret-canary"}]}}),
        json!({"type":"response.incomplete","response":{"id":"resp-authoritative-incomplete","object":"response","status":"incomplete"}}),
    ]);
    incomplete_text.push_str("data: [DONE]\n\n");
    let events = openai.normalize(
        &attempt("openai-authoritative-incomplete"),
        &[incomplete_text.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("openai-incomplete-text-secret-canary"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantTextDelta { .. }))
    );

    let revived_incomplete_tool = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-revived-incomplete","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"revived-call-item","type":"function_call","call_id":"revived-call","name":"read_file","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"revived-call-item","output_index":0,"delta":"{"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"revived-call-item","type":"function_call","call_id":"revived-call","name":"read_file","arguments":"{","status":"incomplete"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"revived-call-item","output_index":0,"arguments":"{\"path\":\"openai-revived-incomplete-secret-canary\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"revived-call-item","type":"function_call","call_id":"revived-call","name":"read_file","arguments":"{\"path\":\"openai-revived-incomplete-secret-canary\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp-revived-incomplete","object":"response","status":"completed","output":[{"id":"revived-call-item","type":"function_call","call_id":"revived-call","name":"read_file","arguments":"{\"path\":\"openai-revived-incomplete-secret-canary\"}","status":"completed"}]}}),
    ]);
    let events = openai.normalize(
        &attempt("openai-incomplete-item-revival"),
        &[revived_incomplete_tool.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("openai-revived-incomplete-secret-canary"));

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let incomplete_tool = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-authoritative-incomplete","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"incomplete-call","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"anthropic-partial-secret-canary"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
        json!({"type":"message_stop"}),
    ]);
    let events = anthropic.normalize(
        &attempt("anthropic-authoritative-incomplete"),
        &[incomplete_tool.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );
    assert!(!has_acceptance(&events));
    assert!(!format!("{events:?}").contains("anthropic-partial-secret-canary"));
    assert!(!events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolArgumentsDelta { .. } | ProviderEvent::ToolCallFinalized { .. }
    )));

    let mut provisional = openai_two_tools("resp-provisional");
    provisional.truncate(provisional.find("event: response.completed").unwrap());
    let events = openai.normalize(
        &attempt("openai-abnormal-eof"),
        &[provisional.into_bytes()],
        NativeTransportEnd::IoError,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::AbnormalEof)
    );

    let gemini = GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap();
    let refused = gemini_single_sse(json!({
        "candidates":[{"index":0,"content":{"parts":[{"text":"blocked"}]},"finishReason":"SAFETY"}],
        "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":1,"totalTokenCount":3}
    }));
    let events = gemini.normalize(
        &attempt("gemini-refused"),
        &[refused.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Refused
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::UsageObserved { usage, .. }
            if usage.finality() == UsageFinality::Final
    )));

    let anthropic = AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap();
    let events = anthropic.normalize(
        &attempt("anthropic-local-abort"),
        &[],
        NativeTransportEnd::LocalAbort,
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::LocalTransportAbort)
    );
}

#[test]
fn target_revision_is_bound_by_the_session_and_oversized_exchange_fails_closed() {
    let future_target = ProviderTargetV1::new(
        ProviderKind::new("openai").unwrap(),
        ProviderEndpointV1::new("https://openai.fixture.invalid", "/v1", "destination").unwrap(),
        AccountProfileIdentity::Anonymous,
        ProviderApiSurfaceV1::new("responses", "future-revision").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
    );
    assert!(OpenAiResponsesAdapter::new(future_target).is_ok());

    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let events = adapter.normalize(
        &attempt("openai-oversized"),
        &[vec![b'x'; 16 * 1024 * 1024 + 1]],
        NativeTransportEnd::CleanEof,
    );
    assert!(!has_acceptance(&events));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
}
