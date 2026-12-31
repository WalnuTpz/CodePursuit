use super::{BASIC_PROMPT, ProviderProbeCheck, exchange_check, not_run, observe_dispatch};
use codepursuit_core::{
    AssistantContinuation, ContextCompiler, ProviderEvent, ProviderRequest, ProviderTargetV1,
    RuntimeDriver, SemanticLedgerEntry, TurnInputSource,
};
use codepursuit_protocol::{ContextEpoch, ModelAttemptId, TurnId};
use codepursuit_providers::{
    HttpProviderPort, anthropic_continuation_contains_thinking, permits_native_replay,
};

const CHECK: &str = "native_continuation";

// Chat carries only reasoning here. An ordinary Messages reply also has a
// continuation, so inspect its typed blocks without exporting their contents.
pub(super) fn has_thinking(surface: &str, state: &AssistantContinuation) -> bool {
    match surface {
        "chat_completions" => !state.as_str().trim().is_empty(),
        "messages" => anthropic_continuation_contains_thinking(state).unwrap_or(false),
        _ => false,
    }
}

/// Reuse the basic exchange on its original port, with the Tool directory
/// cleared. Never retry a rejected continuation.
pub(super) fn probe(
    target: &ProviderTargetV1,
    provider: &mut HttpProviderPort,
    request: &ProviderRequest,
    events: &[ProviderEvent],
) -> ProviderProbeCheck {
    let Some(next) = continuation(target, request, events) else {
        return not_run(CHECK);
    };
    let attempt = next.attempt_id().clone();
    let result = provider.send_native_probe(next);
    let matched = result
        .as_ref()
        .is_ok_and(|events| same_model(target, events));
    let observation = observe_dispatch(&attempt, result, None);
    exchange_check(CHECK, observation.as_ref(), |response| {
        matched && response.completed_assistant
    })
}

fn same_model(target: &ProviderTargetV1, events: &[ProviderEvent]) -> bool {
    let Some(ProviderEvent::Terminal { terminal, .. }) = events.last() else {
        return false;
    };
    let Some(models) = terminal.models() else {
        return false;
    };
    let Some(reported) = models.reported() else {
        return false;
    };
    let requested = target.model().as_str();
    let reported = reported.as_str();
    models.requested() == target.model()
        && if target.provider_kind().as_str() == "gemini" {
            requested.strip_prefix("models/").unwrap_or(requested)
                == reported.strip_prefix("models/").unwrap_or(reported)
        } else {
            requested == reported
        }
}

fn continuation(
    target: &ProviderTargetV1,
    request: &ProviderRequest,
    events: &[ProviderEvent],
) -> Option<ProviderRequest> {
    if request != &super::text_request("provider-probe-basic") || !same_model(target, events) {
        return None;
    }
    let (items, calls) = RuntimeDriver::default()
        .accepted_provider_output(request.attempt_id(), events)
        .ok()?;
    let attempt_id = ModelAttemptId::new("provider-probe-native-attempt").unwrap();
    // Only the Gemini adapter can offer a validated long decode checkpoint.
    // It captured the original wire request and verifies the target again at send.
    if target.provider_kind().as_str() == "gemini"
        && let Some(offer) = events.iter().find_map(|event| match event {
            ProviderEvent::ContinuationOffered { offer, .. } => Some(offer),
            _ => None,
        })
    {
        return Some(ProviderRequest::NativeContinuation {
            attempt_id,
            original_input: offer.original_input.clone()?,
            checkpoints: vec![offer.checkpoint.clone()],
        });
    }

    let ([item], []) = (items.as_slice(), calls.as_slice()) else {
        return None;
    };
    let state = item.continuation()?;
    if item.text().trim().is_empty()
        || state.origin()?.1 != target.model()
        || !permits_native_replay(target, state).ok()?
    {
        return None;
    }
    let turn_id = TurnId::new("provider-probe-basic-turn").unwrap();
    let ledger = [
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: BASIC_PROMPT.to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id,
            attempt_id: request.attempt_id().clone(),
            assistant_item_id: item.assistant_item_id().clone(),
            text: item.text().to_owned(),
            continuation: Some(state.clone()),
        },
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new("provider-probe-native-turn").unwrap(),
            source: TurnInputSource::User,
            input: "Confirm in one word that the previous reply was received.".to_owned(),
            attachments: Vec::new(),
        },
    ];
    let context = ContextCompiler::default()
        .compile(ContextEpoch(1), &ledger)
        .ok()?;
    Some(ProviderRequest::Start {
        attempt_id,
        context,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderModelIdentity, ProviderTransportOptionsFingerprint,
    };
    use codepursuit_providers::{
        AnthropicMessagesAdapter, ChatCompletionsAdapter, ChatCompletionsDialect,
        GeminiGenerateContentAdapter, NativeProviderAdapter, NativeTransportEnd,
        OpenAiResponsesAdapter,
    };
    use serde_json::{Value, json};
    use std::num::NonZeroU32;

    fn target(kind: &str, surface: &str) -> ProviderTargetV1 {
        ProviderTargetV1::new(
            ProviderKind::new(kind).unwrap(),
            ProviderEndpointV1::new("https://probe.invalid", "/v1", "fixture").unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new(surface, "v1").unwrap(),
            ProviderModelIdentity::new("probe").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture").unwrap(),
        )
    }

    fn basic() -> ProviderRequest {
        super::super::text_request("provider-probe-basic")
    }

    fn replay(
        target: &ProviderTargetV1,
        adapter: &dyn NativeProviderAdapter,
        stream: &str,
        limit: u32,
    ) -> Option<Value> {
        let request = basic();
        let limit = NonZeroU32::new(limit);
        let encoded = adapter.encode_request(&request, limit).unwrap();
        assert!(!encoded.carries_native_probe_state());
        let events = adapter.normalize_for_encoded_request(
            &request,
            &encoded,
            target,
            request.attempt_id(),
            &[stream.as_bytes().to_vec()],
            NativeTransportEnd::CleanEof,
        );
        let (items, calls) = RuntimeDriver::default()
            .accepted_provider_output(request.attempt_id(), &events)
            .unwrap();
        assert!(calls.is_empty());
        if limit.is_none() {
            assert_eq!(items.len(), 1);
            assert!(!items[0].text().is_empty());
        }
        let next = continuation(target, &request, &events)?;
        let encoded = adapter.encode_request(&next, limit).unwrap();
        encoded
            .carries_native_probe_state()
            .then(|| serde_json::from_slice(encoded.test_body()).unwrap())
    }

    #[test]
    fn gemini_checkpoint_keeps_the_original_request_and_requires_an_eligible_offer() {
        let target = target("gemini", "generate_content");
        let adapter: &dyn NativeProviderAdapter =
            &GeminiGenerateContentAdapter::new(target.clone()).unwrap();
        let mut response = json!({
            "responseId":"hop", "modelVersion":"models/probe",
            "candidates":[{"index":0, "finishReason":"CONTINUATION", "continuationToken":"opaque",
                "content":{"role":"model","parts":[{"text":"partial"}]}}],
            "usageMetadata":{"candidatesTokenCount":2}
        });
        let next =
            |frame: &Value, limit| replay(&target, adapter, &format!("data: {frame}\n\n"), limit);
        let mut expected: Value = serde_json::from_slice(
            adapter
                .encode_request(&basic(), NonZeroU32::new(70000))
                .unwrap()
                .test_body(),
        )
        .unwrap();
        expected["continuationToken"] = json!("opaque");
        assert_eq!(next(&response, 70000), Some(expected));
        assert_eq!(next(&response, 65536), None);
        response.as_object_mut().unwrap().remove("modelVersion");
        assert_eq!(next(&response, 70000), None);
        response["modelVersion"] = json!("probe");
        response.as_object_mut().unwrap().remove("usageMetadata");
        assert_eq!(next(&response, 70000), None);
    }

    #[test]
    fn gemini_plain_text_does_not_prove_signature_replay() {
        let target = target("gemini", "generate_content");
        let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
        let mut frame = json!({"modelVersion":"probe", "responseId":"reply", "candidates":[{
            "content":{"role":"model","parts":[{"text":"thoughtSignature"}]}, "finishReason":"STOP"
        }]});
        let next = |frame: &Value| replay(&target, &adapter, &format!("data: {frame}\n\n"), 0);
        assert_eq!(next(&frame), None);
        frame["candidates"][0]["content"]["parts"][0]["thoughtSignature"] = json!("   ");
        assert_eq!(next(&frame), None);
        frame["candidates"][0]["content"]["parts"][0]["thoughtSignature"] = json!("private");
        let encoded = next(&frame).unwrap();
        assert_eq!(
            encoded["contents"][1]["parts"][0]["thoughtSignature"],
            "private"
        );
    }

    #[test]
    fn chat_reuses_only_accepted_private_state_from_the_original_basic_exchange() {
        let target = target("deepseek", "chat_completions");
        let adapter =
            ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::DeepSeek).unwrap();
        let stream = "data: {\"id\":\"id\",\"model\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\",\"reasoning_content\":\"private\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let body = replay(&target, &adapter, stream, 0).unwrap();
        assert_eq!(body["messages"][1]["reasoning_content"], "private");
        assert_eq!(body["messages"][0]["content"], BASIC_PROMPT);
        assert_eq!(
            replay(&target, &adapter, &stream.replace("private", ""), 0),
            None
        );
        assert_eq!(
            replay(&target, &adapter, &stream.replace("private", "   "), 0),
            None
        );
        let request = basic();
        let mut events = adapter.normalize(
            request.attempt_id(),
            &[stream.as_bytes().to_vec()],
            NativeTransportEnd::CleanEof,
        );
        assert!(super::super::reasoning_observed(
            "chat_completions",
            &events
        ));
        let wrong = super::super::start_request(
            request.attempt_id().clone(),
            TurnId::new("other").unwrap(),
            "other prompt".to_owned(),
        );
        assert!(continuation(&target, &wrong, &events).is_none());
        // DeepSeek permits textual reasoning across models in a Session.
        // A per-model probe cannot count such history as evidence.
        for (connection, model) in [
            ([0; 32], target.model().clone()),
            (
                target.connection_digest(),
                ProviderModelIdentity::new("other").unwrap(),
            ),
        ] {
            let mut foreign = events.clone();
            for event in &mut foreign {
                if let ProviderEvent::AssistantContinuation { continuation, .. } = event {
                    *continuation = continuation.clone().with_origin(connection, model.clone());
                }
            }
            assert!(continuation(&target, &request, &foreign).is_none());
        }
        events.retain(|event| !matches!(event, ProviderEvent::AssistantProposalAccepted { .. }));
        assert!(continuation(&target, &request, &events).is_none());
    }

    #[test]
    fn custom_chat_requires_reasoning_outside_the_visible_reply() {
        let target = target("custom", "chat_completions");
        let adapter =
            ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
        let stream = r#"{"id":"id","model":"probe","choices":[{"index":0,"delta":{"content":"reasoning","reasoning":"private"},"finish_reason":"stop"}]}"#;
        let stream = format!("data: {stream}\n\ndata: [DONE]\n\n");
        let body = replay(&target, &adapter, &stream, 0).unwrap();
        assert_eq!(body["messages"][1]["reasoning"], "private");
        assert_eq!(
            replay(&target, &adapter, &stream.replace("private", "   "), 0),
            None
        );
    }

    #[test]
    fn anthropic_replays_redacted_thinking_without_counting_a_public_message() {
        let target = target("anthropic", "messages");
        let adapter = AnthropicMessagesAdapter::new(target.clone()).unwrap();
        let mut frames = vec![
            json!({"type":"message_start","message":{"id":"message","type":"message","role":"assistant","model":"probe","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"private"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"ok"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ];
        let next = |frames: &[Value]| {
            let stream = frames
                .iter()
                .map(|frame| {
                    format!(
                        "event: {}\ndata: {frame}\n\n",
                        frame["type"].as_str().unwrap()
                    )
                })
                .collect::<String>();
            let events = adapter.normalize(
                basic().attempt_id(),
                &[stream.as_bytes().to_vec()],
                NativeTransportEnd::CleanEof,
            );
            assert_eq!(
                super::super::reasoning_observed("messages", &events),
                matches!(
                    frames[1]["content_block"]["type"].as_str(),
                    Some("redacted_thinking" | "thinking")
                )
            );
            replay(&target, &adapter, &stream, 0)
        };
        assert_eq!(
            next(&frames).unwrap()["messages"][1]["content"][0]["data"],
            "private"
        );
        frames[1]["content_block"] = json!({"type":"thinking","thinking":"","signature":"signed"});
        assert_eq!(
            next(&frames).unwrap()["messages"][1]["content"][0]["signature"],
            "signed"
        );
        frames.drain(1..3);
        assert_eq!(next(&frames), None);
    }

    #[test]
    fn responses_replays_encrypted_reasoning_without_counting_an_ordinary_message_id() {
        check_responses_replay("openai");
    }

    #[test]
    fn deepseek_responses_replays_reasoning_text_without_encrypted_content() {
        check_responses_replay("deepseek");
    }

    fn check_responses_replay(kind: &str) {
        let target = target(kind, "responses");
        let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
        for private in [true, false] {
            let reasoning = if kind == "deepseek" {
                json!({"type":"reasoning","id":"rs","content":[{"type":"reasoning_text","text":"private"}]})
            } else {
                json!({"type":"reasoning","id":"rs","summary":[],"encrypted_content":"private"})
            };
            let text = json!({"type":"output_text","text":"ready","annotations":[]});
            let message = json!({"type":"message","id":"msg","role":"assistant","status":"completed","content":[text]});
            let index = usize::from(private);
            let mut frames = vec![
                json!({"type":"response.created","response":{"id":"response","object":"response","model":"probe","status":"in_progress"}}),
            ];
            let mut output = Vec::new();
            if private {
                frames.push(
                    json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
                );
                frames.push(
                    json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                );
                output.push(reasoning);
            }
            output.push(message.clone());
            frames.extend([
                json!({"type":"response.output_item.added","output_index":index,"item":{"id":"msg","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.content_part.added","item_id":"msg","output_index":index,"content_index":0,"part":{"type":"output_text","text":""}}),
                json!({"type":"response.output_text.delta","item_id":"msg","output_index":index,"content_index":0,"delta":"ready"}),
                json!({"type":"response.output_text.done","item_id":"msg","output_index":index,"content_index":0,"text":"ready"}),
                json!({"type":"response.content_part.done","item_id":"msg","output_index":index,"content_index":0,"part":text}),
                json!({"type":"response.output_item.done","output_index":index,"item":message}),
                json!({"type":"response.completed","response":{"id":"response","object":"response","model":"probe","status":"completed","output":output}}),
            ]);
            let mut stream = String::new();
            for (i, frame) in frames.iter_mut().enumerate() {
                frame["sequence_number"] = json!(i);
                stream.push_str(&format!("data: {frame}\n\n"));
            }
            if private {
                assert_eq!(
                    replay(&target, &adapter, &stream.replace("private", "   "), 0),
                    None
                );
            }
            let next = replay(&target, &adapter, &stream, 0);
            if private && kind == "deepseek" {
                let body = next.unwrap();
                assert_eq!(body["input"][1]["content"][0]["type"], "reasoning_text");
                assert_eq!(body["input"][1]["content"][0]["text"], "private");
                assert!(body["input"][1].get("encrypted_content").is_none());
            } else if private {
                assert_eq!(next.unwrap()["input"][1]["encrypted_content"], "private");
            } else {
                assert_eq!(next, None);
            }
        }
    }
}
