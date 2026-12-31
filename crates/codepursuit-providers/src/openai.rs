use crate::common::{
    NativeProviderAdapter, NativeProviderLivePreview, NativeReasoningEffort, NativeSseDecoder,
    NativeSseFrame, NativeTransportEnd, ProviderAdapterError, ReportedModel,
    assistant_continuation_event, classified_failure, model_mismatch_events, parse_sse_frames,
    protocol_failure_events, protocol_failure_events_with_detail, terminal_for_missing_proof,
};
use crate::context_budget::ProviderContextBudgetConsumer;
use crate::openai_parts::encode_continuation;
use crate::request::{
    EncodedProviderRequest, ProviderToolDefinition, ProviderToolNameMap,
    encode_openai_responses_request, sealed::NativeProviderRequestEncoder,
};
use codepursuit_core::{
    ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderEvent, ProviderRequest,
    ProviderServiceTier, ProviderTargetV1, ProviderTerminal, ProviderUsage, UsageFinality,
    UsageSource,
};
use codepursuit_protocol::{AssistantItemId, ModelAttemptId, ToolCallId};

const MAX_NATIVE_RESPONSE_ID_BYTES: usize = 512;

#[derive(Clone, PartialEq, Eq)]
enum DoneMetadata {
    Message { phase: Option<String> },
    Reasoning { encrypted_content: Option<String> },
}

#[derive(Clone, PartialEq, Eq)]
enum OutputItem {
    Message {
        item_id: String,
        output_index: u64,
        assistant_item_id: AssistantItemId,
        content: Option<MessageContent>,
        done: bool,
        incomplete: bool,
        done_metadata: Option<DoneMetadata>,
    },
    FunctionCall {
        item_id: String,
        output_index: u64,
        call_id: ToolCallId,
        name: String,
        arguments: String,
        arguments_done: bool,
        done: bool,
        incomplete: bool,
    },
    Reasoning {
        item_id: String,
        output_index: u64,
        summary: Option<OpaqueReasoningText>,
        content: Option<OpaqueReasoningText>,
        done: bool,
        incomplete: bool,
        done_metadata: Option<DoneMetadata>,
    },
}

#[derive(Clone, PartialEq, Eq)]
struct OpaqueReasoningText {
    text: String,
    text_done: bool,
    part_done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MessageContent {
    OutputText {
        text: String,
        text_done: bool,
        part_done: bool,
    },
    Refusal {
        refusal_done: bool,
        part_done: bool,
    },
}

impl OutputItem {
    fn item_id(&self) -> &str {
        match self {
            Self::Message { item_id, .. }
            | Self::FunctionCall { item_id, .. }
            | Self::Reasoning { item_id, .. } => item_id,
        }
    }

    fn output_index(&self) -> u64 {
        match self {
            Self::Message { output_index, .. }
            | Self::FunctionCall { output_index, .. }
            | Self::Reasoning { output_index, .. } => *output_index,
        }
    }

    fn done(&self) -> bool {
        match self {
            Self::Message {
                done, incomplete, ..
            }
            | Self::FunctionCall {
                done, incomplete, ..
            }
            | Self::Reasoning {
                done, incomplete, ..
            } => *done && !*incomplete,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiResponsesAdapter {
    target: ProviderTargetV1,
    tools: Vec<ProviderToolDefinition>,
    reasoning_effort: Option<NativeReasoningEffort>,
    service_tier: Option<ProviderServiceTier>,
}

impl OpenAiResponsesAdapter {
    pub fn new(target: ProviderTargetV1) -> Result<Self, ProviderAdapterError> {
        if !matches!(
            (target.provider_kind().as_str(), target.api_surface().name()),
            ("openai", "responses") | ("deepseek", "responses")
        ) {
            return Err(ProviderAdapterError::new(
                "Responses adapter requires an OpenAI or DeepSeek Responses target",
            ));
        }
        Ok(Self {
            target,
            tools: Vec::new(),
            reasoning_effort: None,
            service_tier: None,
        })
    }

    pub fn tools(mut self, tools: Vec<ProviderToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    /// Validate a requested tier before configuring or dispatching a session.
    /// The confirmed response may report a different or newly introduced token.
    pub fn validate_service_tier(
        target: &ProviderTargetV1,
        tier: &ProviderServiceTier,
    ) -> Result<(), ProviderAdapterError> {
        if target.provider_kind().as_str() != "openai" || target.api_surface().name() != "responses"
        {
            return Err(ProviderAdapterError::new(
                "service tier requires the OpenAI responses API surface",
            ));
        }
        const TIERS: &[&str] = &[
            "auto",
            "default",
            "flex",
            "scale",
            "priority",
            "fast",
            "ultrafast",
        ];
        if !TIERS.contains(&tier.as_str()) {
            static INVALID_TIER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
                format!("service tier must be one of {}", TIERS.join(", "))
            });
            return Err(ProviderAdapterError::new(&INVALID_TIER));
        }
        Ok(())
    }

    fn normalize_checked(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
        request: Option<&ProviderRequest>,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let (frames, malformed_tail) = parse_sse_frames(chunks, transport_end)?;
        let mut state = OpenAiNormalizationState::new(self.is_deepseek_responses());
        let mut reported = ReportedModel::default();
        for frame in frames {
            if matches!(
                frame.value.get("type").and_then(serde_json::Value::as_str),
                Some(
                    "response.created"
                        | "response.in_progress"
                        | "response.queued"
                        | "response.completed"
                        | "response.failed"
                        | "response.incomplete"
                )
            ) && let Some(model) = frame.value.pointer("/response/model")
            {
                reported.observe(model.as_str());
            }
            state.process_frame(attempt_id, frame)?;
        }
        let snapshot = reported.verified_snapshot(&self.target);
        let source = snapshot.as_ref().unwrap_or(&self.target);
        let different_model = reported.mismatches(source.model().as_str());
        let alias = crate::common::documented_snapshot(&self.target).is_some();
        let public_text = !state.items.is_empty()
            && state.items.iter().all(|item| {
                matches!(
                    item,
                    OutputItem::Message {
                        content: Some(MessageContent::OutputText { .. }),
                        ..
                    }
                )
            });
        let unresolved_private_state = alias
            && snapshot.is_none()
            && state
                .items
                .iter()
                .any(|item| matches!(item, OutputItem::Reasoning { .. }));
        if unresolved_private_state
            || (different_model
                && !(reported.consistent()
                    && state.completion_seen
                    && transport_end == NativeTransportEnd::CleanEof
                    && !malformed_tail
                    && public_text))
        {
            return Ok(reported.attach(
                &self.target,
                model_mismatch_events(
                    attempt_id,
                    transport_end,
                    "responses_model_mismatch",
                    state.usage,
                ),
            ));
        }
        let mut events = state.finish(
            source,
            attempt_id,
            transport_end,
            malformed_tail,
            !(public_text && (alias || different_model)),
        )?;
        if self.is_deepseek_responses() {
            let names = match request {
                Some(request) => ProviderToolNameMap::for_request(&self.tools, request)?,
                None => ProviderToolNameMap::new(&self.tools)?,
            };
            canonicalize_tool_call_names(&mut events, &names);
        }
        Ok(reported.attach(&self.target, events))
    }

    fn is_deepseek_responses(&self) -> bool {
        self.target.provider_kind().as_str() == "deepseek"
            && self.target.api_surface().name() == "responses"
    }

    fn normalization_failure(
        &self,
        attempt_id: &ModelAttemptId,
        transport_end: NativeTransportEnd,
        error: ProviderAdapterError,
    ) -> Vec<ProviderEvent> {
        let diagnostic = if self.is_deepseek_responses() {
            "deepseek_responses_native_protocol_rejected"
        } else {
            "openai_native_protocol_rejected"
        };
        if error.detail().starts_with("OpenAI response service_tier ") {
            protocol_failure_events_with_detail(
                attempt_id,
                transport_end,
                diagnostic,
                error.detail(),
            )
        } else {
            protocol_failure_events(attempt_id, transport_end, diagnostic)
        }
    }
}

impl NativeProviderRequestEncoder for OpenAiResponsesAdapter {
    fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<NativeReasoningEffort>,
        anthropic_thinking: Option<crate::AnthropicThinking>,
        gemini_thinking: Option<crate::GeminiThinking>,
    ) -> Result<(), ProviderAdapterError> {
        if anthropic_thinking.is_some() {
            return Err(ProviderAdapterError::new(
                "Anthropic thinking control is not available on this Provider",
            ));
        }
        if gemini_thinking.is_some() {
            return Err(ProviderAdapterError::new(
                "Gemini thinking control is not available on this Provider",
            ));
        }
        self.target = self.target.with_model(model);
        self.reasoning_effort = effort;
        Ok(())
    }

    fn encode_request(
        &self,
        request: &ProviderRequest,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<EncodedProviderRequest, ProviderAdapterError> {
        encode_openai_responses_request(
            &self.target,
            &self.tools,
            request,
            max_output_tokens,
            self.reasoning_effort.as_ref(),
            self.service_tier.as_ref(),
        )
    }
}

impl NativeProviderAdapter for OpenAiResponsesAdapter {
    fn set_service_tier(
        &mut self,
        service_tier: Option<ProviderServiceTier>,
    ) -> Result<(), ProviderAdapterError> {
        if let Some(tier) = &service_tier {
            Self::validate_service_tier(&self.target, tier)?;
        }
        self.service_tier = service_tier;
        Ok(())
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), ProviderAdapterError> {
        self.tools = tools;
        Ok(())
    }

    fn context_budget_consumer(
        &self,
        max_output_tokens: Option<std::num::NonZeroU32>,
        limits: Option<codepursuit_core::ModelContextLimits>,
    ) -> Result<
        std::sync::Arc<dyn codepursuit_core::ContextBudgetConsumer>,
        codepursuit_core::ContextBudgetError,
    > {
        ProviderContextBudgetConsumer::openai(
            self.target.clone(),
            self.tools.clone(),
            self.reasoning_effort.clone(),
            self.service_tier.clone(),
            max_output_tokens,
            limits,
        )
        .map(|consumer| {
            std::sync::Arc::new(consumer)
                as std::sync::Arc<dyn codepursuit_core::ContextBudgetConsumer>
        })
    }

    fn live_preview(
        &self,
        attempt_id: &ModelAttemptId,
    ) -> Option<Box<dyn NativeProviderLivePreview>> {
        let tool_names = self
            .is_deepseek_responses()
            .then(|| ProviderToolNameMap::new(&self.tools))
            .transpose()
            .ok()?;
        Some(Box::new(OpenAiLivePreview::new(
            attempt_id,
            tool_names,
            self.is_deepseek_responses(),
        )))
    }

    fn live_preview_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
    ) -> Option<Box<dyn NativeProviderLivePreview>> {
        let tool_names = self
            .is_deepseek_responses()
            .then(|| ProviderToolNameMap::for_request(&self.tools, request))
            .transpose()
            .ok()?;
        Some(Box::new(OpenAiLivePreview::new(
            attempt_id,
            tool_names,
            self.is_deepseek_responses(),
        )))
    }

    fn normalize(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        self.normalize_checked(attempt_id, chunks, transport_end, None)
            .unwrap_or_else(|error| self.normalization_failure(attempt_id, transport_end, error))
    }

    fn normalize_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        self.normalize_checked(attempt_id, chunks, transport_end, Some(request))
            .unwrap_or_else(|error| self.normalization_failure(attempt_id, transport_end, error))
    }
}

fn canonicalize_tool_call_names(events: &mut [ProviderEvent], names: &ProviderToolNameMap) {
    for event in events {
        if let ProviderEvent::ToolCallStarted { name, .. } = event {
            *name = names.canonical_name(name).to_owned();
        }
    }
}

fn responses_failure(error: &serde_json::Value, event: &serde_json::Value) -> ProviderTerminal {
    crate::common::classified_stream_failure(
        crate::common::openai_error_code(error),
        error.get("headers").or_else(|| event.get("headers")),
    )
}

fn discard_provisional_output(events: &mut Vec<ProviderEvent>) {
    events.retain(|event| matches!(event, ProviderEvent::DiagnosticObserved { .. }));
}

fn require_response_started(response_id: Option<&str>) -> Result<(), ProviderAdapterError> {
    if response_id.is_none() {
        return Err(ProviderAdapterError::new(
            "OpenAI output lifecycle precedes response.created",
        ));
    }
    Ok(())
}

fn response_identity(value: &serde_json::Value) -> Result<&str, ProviderAdapterError> {
    value
        .pointer("/response/id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty() && value.len() <= MAX_NATIVE_RESPONSE_ID_BYTES)
        .ok_or_else(|| ProviderAdapterError::new("OpenAI response identity is missing or invalid"))
}

fn validate_response_created(value: &serde_json::Value) -> Result<(), ProviderAdapterError> {
    if value
        .pointer("/response/object")
        .and_then(|value| value.as_str())
        != Some("response")
        || value
            .pointer("/response/status")
            .and_then(|value| value.as_str())
            != Some("in_progress")
    {
        return Err(ProviderAdapterError::new(
            "OpenAI response.created has an invalid response shape",
        ));
    }
    Ok(())
}

fn validate_response_identity(
    value: &serde_json::Value,
    expected: Option<&str>,
) -> Result<(), ProviderAdapterError> {
    let Some(expected) = expected else {
        return Err(ProviderAdapterError::new(
            "OpenAI terminal lifecycle precedes response.created",
        ));
    };
    if response_identity(value)? != expected {
        return Err(ProviderAdapterError::new(
            "OpenAI response identity changed within an exchange",
        ));
    }
    Ok(())
}

fn validate_response_status(
    value: &serde_json::Value,
    expected: &'static str,
) -> Result<(), ProviderAdapterError> {
    if value
        .pointer("/response/object")
        .and_then(|value| value.as_str())
        != Some("response")
        || value
            .pointer("/response/status")
            .and_then(|value| value.as_str())
            != Some(expected)
    {
        return Err(ProviderAdapterError::new(
            "OpenAI terminal event does not match its response status",
        ));
    }
    Ok(())
}

fn validate_completed_response_details(
    value: &serde_json::Value,
) -> Result<(), ProviderAdapterError> {
    let response = value
        .get("response")
        .and_then(|value| value.as_object())
        .ok_or_else(|| ProviderAdapterError::new("OpenAI completed response is not an object"))?;
    if ["error", "incomplete_details"]
        .into_iter()
        .any(|field| response.get(field).is_some_and(|value| !value.is_null()))
    {
        return Err(ProviderAdapterError::new(
            "OpenAI completed response contains non-success details",
        ));
    }
    Ok(())
}

fn validate_terminal_output(
    value: &serde_json::Value,
    items: &[OutputItem],
    deepseek_responses: bool,
) -> Result<(), ProviderAdapterError> {
    let output = value
        .pointer("/response/output")
        .and_then(|value| value.as_array())
        .filter(|output| output.len() == items.len())
        .ok_or_else(|| {
            ProviderAdapterError::new(
                "OpenAI completed response output does not cover the streamed items",
            )
        })?;
    for (position, (observed, expected)) in output.iter().zip(items).enumerate() {
        if expected.output_index() != position as u64
            || observed.get("id").and_then(|value| value.as_str()) != Some(expected.item_id())
            || !expected.done()
        {
            return Err(ProviderAdapterError::new(
                "OpenAI completed response output identity does not match its stream",
            ));
        }
        match expected {
            OutputItem::Message {
                content,
                done_metadata,
                ..
            } => {
                if observed.get("type").and_then(|value| value.as_str()) != Some("message")
                    || observed.get("role").and_then(|value| value.as_str()) != Some("assistant")
                    || observed.get("status").and_then(|value| value.as_str()) != Some("completed")
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed response message does not match its stream",
                    ));
                }
                let parts = observed
                    .get("content")
                    .and_then(|value| value.as_array())
                    .filter(|parts| parts.len() == 1)
                    .ok_or_else(|| {
                        ProviderAdapterError::new(
                            "OpenAI completed response message content is invalid",
                        )
                    })?;
                let part = &parts[0];
                let matches = match content {
                    Some(MessageContent::OutputText { text, .. }) => {
                        part.get("type").and_then(|value| value.as_str()) == Some("output_text")
                            && part.get("text").and_then(|value| value.as_str())
                                == Some(text.as_str())
                    }
                    Some(MessageContent::Refusal { .. }) => {
                        part.get("type").and_then(|value| value.as_str()) == Some("refusal")
                            && part
                                .get("refusal")
                                .and_then(|value| value.as_str())
                                .is_some()
                    }
                    None => false,
                };
                if !matches {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed response message content contradicts its stream",
                    ));
                }
                validate_done_metadata(done_metadata.as_ref(), observed)?;
            }
            OutputItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                validate_optional_item_status(observed, "completed")?;
                validate_direct_function_call(observed)?;
                if observed.get("type").and_then(|value| value.as_str()) != Some("function_call")
                    || observed.get("call_id").and_then(|value| value.as_str())
                        != Some(call_id.as_str())
                    || observed.get("name").and_then(|value| value.as_str()) != Some(name.as_str())
                    || observed.get("arguments").and_then(|value| value.as_str())
                        != Some(arguments.as_str())
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed response Tool call contradicts its stream",
                    ));
                }
            }
            OutputItem::Reasoning {
                summary,
                content,
                done_metadata,
                ..
            } => {
                validate_optional_item_status(observed, "completed")?;
                validate_reasoning_item(observed, deepseek_responses)?;
                if observed.get("type").and_then(|value| value.as_str()) != Some("reasoning")
                    || !reasoning_summary_matches(observed, summary.as_ref(), deepseek_responses)?
                    || !reasoning_content_matches(observed, content.as_ref())?
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed response reasoning item contradicts its stream",
                    ));
                }
                validate_done_metadata(done_metadata.as_ref(), observed)?;
            }
        }
    }
    Ok(())
}

fn message_phase(item: &serde_json::Value) -> Result<Option<String>, ProviderAdapterError> {
    match item.get("phase") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(phase))
            if matches!(phase.as_str(), "commentary" | "final_answer") =>
        {
            Ok(Some(phase.clone()))
        }
        Some(serde_json::Value::String(_)) => Err(ProviderAdapterError::new(
            "OpenAI message phase is unsupported",
        )),
        Some(_) => Err(ProviderAdapterError::new(
            "OpenAI message phase has an invalid native shape",
        )),
    }
}

fn encrypted_content_value(item: &serde_json::Value) -> Result<Option<&str>, ProviderAdapterError> {
    match item.get("encrypted_content") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(content)) => Ok(Some(content.as_str())),
        Some(_) => Err(ProviderAdapterError::new(
            "OpenAI reasoning encrypted content has an invalid native shape",
        )),
    }
}

fn validate_done_metadata(
    done_metadata: Option<&DoneMetadata>,
    completed_output: &serde_json::Value,
) -> Result<(), ProviderAdapterError> {
    let done_metadata = done_metadata.ok_or_else(|| {
        ProviderAdapterError::new("OpenAI output item completion has no authoritative metadata")
    })?;
    let matches = match done_metadata {
        DoneMetadata::Message { phase } => {
            let observed = message_phase(completed_output)?;
            phase == &observed
        }
        DoneMetadata::Reasoning { encrypted_content } => {
            let observed = encrypted_content_value(completed_output)?.map(str::to_owned);
            encrypted_content == &observed
        }
    };
    if !matches {
        return Err(ProviderAdapterError::new(
            "OpenAI output item completion contradicts the completed response",
        ));
    }
    Ok(())
}

fn validate_optional_item_status(
    item: &serde_json::Value,
    expected: &'static str,
) -> Result<(), ProviderAdapterError> {
    match item.get("status") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::String(status)) if status == expected => Ok(()),
        _ => Err(ProviderAdapterError::new(
            "OpenAI optional output item status is invalid",
        )),
    }
}

fn validate_direct_function_call(item: &serde_json::Value) -> Result<(), ProviderAdapterError> {
    let object = item
        .as_object()
        .ok_or_else(|| ProviderAdapterError::new("OpenAI function call item is not an object"))?;
    if !matches!(
        object.get("namespace"),
        None | Some(serde_json::Value::Null)
    ) {
        return Err(ProviderAdapterError::new(
            "OpenAI namespaced Tool routing is unsupported",
        ));
    }
    match object.get("caller") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::Object(caller))
            if caller.len() == 1
                && caller.get("type").and_then(|value| value.as_str()) == Some("direct") =>
        {
            Ok(())
        }
        Some(_) => Err(ProviderAdapterError::new(
            "OpenAI program-routed Tool calls are unsupported",
        )),
    }
}

fn validate_reasoning_item(
    item: &serde_json::Value,
    deepseek_responses: bool,
) -> Result<(), ProviderAdapterError> {
    if !item.is_object()
        || item.get("type").and_then(|value| value.as_str()) != Some("reasoning")
        || reasoning_summary_text(item, deepseek_responses).is_err()
        || encrypted_content_value(item).is_err()
        || reasoning_content_text(item).is_err()
    {
        return Err(ProviderAdapterError::new(
            "OpenAI reasoning item has an invalid native shape",
        ));
    }
    Ok(())
}

fn reasoning_content_text(item: &serde_json::Value) -> Result<Option<&str>, ProviderAdapterError> {
    match item.get("content") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Array(content)) if content.is_empty() => Ok(None),
        Some(serde_json::Value::Array(content)) if content.len() == 1 => {
            let part = content[0].as_object().ok_or_else(|| {
                ProviderAdapterError::new("OpenAI reasoning content is not an object")
            })?;
            if part.get("type").and_then(|value| value.as_str()) != Some("reasoning_text") {
                return Err(ProviderAdapterError::new(
                    "OpenAI reasoning content has an invalid native shape",
                ));
            }
            part.get("text")
                .and_then(|value| value.as_str())
                .map(Some)
                .ok_or_else(|| {
                    ProviderAdapterError::new("OpenAI reasoning content text is missing")
                })
        }
        Some(_) => Err(ProviderAdapterError::new(
            "OpenAI reasoning content has an unsupported shape",
        )),
    }
}

fn reasoning_content_matches(
    item: &serde_json::Value,
    expected: Option<&OpaqueReasoningText>,
) -> Result<bool, ProviderAdapterError> {
    let observed = reasoning_content_text(item)?;
    Ok(match expected {
        None => observed.is_none(),
        Some(expected) => {
            expected.text_done && expected.part_done && observed == Some(expected.text.as_str())
        }
    })
}

fn reasoning_summary_text(
    item: &serde_json::Value,
    deepseek_responses: bool,
) -> Result<Option<&str>, ProviderAdapterError> {
    let Some(summary_value) = item.get("summary") else {
        return if deepseek_responses {
            Ok(None)
        } else {
            Err(ProviderAdapterError::new(
                "OpenAI reasoning summary is missing",
            ))
        };
    };
    let Some(summary) = summary_value.as_array() else {
        return Err(ProviderAdapterError::new(
            "OpenAI reasoning summary is not an array",
        ));
    };
    if deepseek_responses && !summary.is_empty() {
        return Err(ProviderAdapterError::new(
            "DeepSeek Responses does not support reasoning summaries",
        ));
    }
    match summary.as_slice() {
        [] => Ok(None),
        [entry] => {
            let entry = entry.as_object().ok_or_else(|| {
                ProviderAdapterError::new("OpenAI reasoning summary is not an object")
            })?;
            if entry.get("type").and_then(|value| value.as_str()) != Some("summary_text") {
                return Err(ProviderAdapterError::new(
                    "OpenAI reasoning summary has an invalid native shape",
                ));
            }
            entry
                .get("text")
                .and_then(|value| value.as_str())
                .map(Some)
                .ok_or_else(|| {
                    ProviderAdapterError::new("OpenAI reasoning summary text is missing")
                })
        }
        _ => Err(ProviderAdapterError::new(
            "OpenAI adapter supports only one reasoning summary part",
        )),
    }
}

fn reasoning_summary_matches(
    item: &serde_json::Value,
    expected: Option<&OpaqueReasoningText>,
    deepseek_responses: bool,
) -> Result<bool, ProviderAdapterError> {
    let observed = reasoning_summary_text(item, deepseek_responses)?;
    Ok(match expected {
        None => observed.is_none(),
        Some(expected) => {
            expected.text_done && expected.part_done && observed == Some(expected.text.as_str())
        }
    })
}

fn completed_opaque_reasoning_text(value: Option<&str>) -> Option<OpaqueReasoningText> {
    value.map(|text| OpaqueReasoningText {
        text: text.to_owned(),
        text_done: true,
        part_done: true,
    })
}

fn validate_sequence(
    value: &serde_json::Value,
    last_sequence: &mut Option<u64>,
) -> Result<(), ProviderAdapterError> {
    let sequence = required_u64(
        value.get("sequence_number"),
        "OpenAI sequence number is missing",
    )?;
    if last_sequence.is_some_and(|last| sequence <= last) {
        return Err(ProviderAdapterError::new(
            "OpenAI event sequence is not strictly increasing",
        ));
    }
    *last_sequence = Some(sequence);
    Ok(())
}

fn event_item_identity(value: &serde_json::Value) -> Result<(String, u64), ProviderAdapterError> {
    Ok((
        required_string(value.get("item_id"), "OpenAI item identity is missing")?,
        required_u64(value.get("output_index"), "OpenAI output index is missing")?,
    ))
}

fn require_primary_content_index(value: &serde_json::Value) -> Result<(), ProviderAdapterError> {
    if required_u64(
        value.get("content_index"),
        "OpenAI content index is missing",
    )? != 0
    {
        return Err(ProviderAdapterError::new(
            "OpenAI adapter supports only the primary content part",
        ));
    }
    Ok(())
}

fn require_primary_summary_index(value: &serde_json::Value) -> Result<(), ProviderAdapterError> {
    if required_u64(
        value.get("summary_index"),
        "OpenAI summary index is missing",
    )? != 0
    {
        return Err(ProviderAdapterError::new(
            "OpenAI adapter supports only the primary reasoning summary part",
        ));
    }
    Ok(())
}

fn find_item<'a>(
    items: &'a [OutputItem],
    item_id: &str,
    output_index: u64,
) -> Result<&'a OutputItem, ProviderAdapterError> {
    items
        .iter()
        .find(|item| item.item_id() == item_id && item.output_index() == output_index)
        .ok_or_else(|| {
            ProviderAdapterError::new("OpenAI event does not match a started output item")
        })
}

fn find_item_mut<'a>(
    items: &'a mut [OutputItem],
    item_id: &str,
    output_index: u64,
) -> Result<&'a mut OutputItem, ProviderAdapterError> {
    items
        .iter_mut()
        .find(|item| item.item_id() == item_id && item.output_index() == output_index)
        .ok_or_else(|| {
            ProviderAdapterError::new("OpenAI event does not match a started output item")
        })
}

fn record_done_metadata(
    item: &mut OutputItem,
    completed: &serde_json::Value,
) -> Result<(), ProviderAdapterError> {
    match item {
        OutputItem::Message { done_metadata, .. } => {
            *done_metadata = Some(DoneMetadata::Message {
                phase: message_phase(completed)?,
            });
        }
        OutputItem::FunctionCall { .. } => {}
        OutputItem::Reasoning { done_metadata, .. } => {
            *done_metadata = Some(DoneMetadata::Reasoning {
                encrypted_content: encrypted_content_value(completed)?.map(str::to_owned),
            });
        }
    }
    Ok(())
}

fn required_u64(
    value: Option<&serde_json::Value>,
    detail: &'static str,
) -> Result<u64, ProviderAdapterError> {
    value
        .and_then(|value| value.as_u64())
        .ok_or_else(|| ProviderAdapterError::new(detail))
}

fn required_string(
    value: Option<&serde_json::Value>,
    detail: &'static str,
) -> Result<String, ProviderAdapterError> {
    value
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ProviderAdapterError::new(detail))
}

fn required_string_allow_empty(
    value: Option<&serde_json::Value>,
    detail: &'static str,
) -> Result<String, ProviderAdapterError> {
    value
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or_else(|| ProviderAdapterError::new(detail))
}

fn rejected_diagnostic(
    attempt_id: &ModelAttemptId,
    event_type: &str,
) -> Result<ProviderEvent, ProviderAdapterError> {
    Ok(ProviderEvent::DiagnosticObserved {
        attempt_id: attempt_id.clone(),
        diagnostic: ProviderDiagnostic::new(
            event_type,
            ProviderDiagnosticDisposition::RejectedUnsafe,
        )
        .map_err(|_| ProviderAdapterError::new("invalid OpenAI diagnostic event type"))?,
    })
}

fn optional_diagnostic(
    attempt_id: &ModelAttemptId,
    event_type: &str,
) -> Result<ProviderEvent, ProviderAdapterError> {
    Ok(ProviderEvent::DiagnosticObserved {
        attempt_id: attempt_id.clone(),
        diagnostic: ProviderDiagnostic::new(
            event_type,
            ProviderDiagnosticDisposition::IgnoredOptional,
        )
        .map_err(|_| ProviderAdapterError::new("invalid OpenAI diagnostic event type"))?,
    })
}

fn openai_usage(value: &serde_json::Value) -> Option<Result<ProviderUsage, ProviderAdapterError>> {
    let input = value.get("input_tokens").and_then(|value| value.as_u64());
    let output = value.get("output_tokens").and_then(|value| value.as_u64());
    let total = value.get("total_tokens").and_then(|value| value.as_u64());
    let cached = value
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(|value| value.as_u64());
    let reasoning = value
        .pointer("/output_tokens_details/reasoning_tokens")
        .and_then(|value| value.as_u64());
    if [input, output, total, cached, reasoning]
        .into_iter()
        .all(|value| value.is_none())
    {
        return None;
    }
    Some(
        ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            input,
            output,
            cached,
            reasoning,
            total,
        )
        .map_err(|_| ProviderAdapterError::new("OpenAI usage counters are inconsistent")),
    )
}

fn response_service_tier(
    value: &serde_json::Value,
) -> Result<Option<ProviderServiceTier>, ProviderAdapterError> {
    match value.pointer("/response/service_tier") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(tier)) => ProviderServiceTier::new(tier.as_str())
            .map(Some)
            .map_err(|_| {
                ProviderAdapterError::new("OpenAI response service_tier is an invalid token")
            }),
        Some(_) => Err(ProviderAdapterError::new(
            "OpenAI response service_tier must be a string or null",
        )),
    }
}

struct OpenAiNormalizationState {
    events: Vec<ProviderEvent>,
    items: Vec<OutputItem>,
    response_id: Option<String>,
    last_sequence: Option<u64>,
    explicit_terminal: Option<ProviderTerminal>,
    completion_seen: bool,
    done_marker_seen: bool,
    rejected_unknown: bool,
    usage: Option<ProviderUsage>,
    service_tier: Option<ProviderServiceTier>,
    completed_output: Option<Vec<serde_json::Value>>,
    deepseek_responses: bool,
}

impl OpenAiNormalizationState {
    fn new(deepseek_responses: bool) -> Self {
        Self {
            events: Vec::new(),
            items: Vec::new(),
            response_id: None,
            last_sequence: None,
            explicit_terminal: None,
            completion_seen: false,
            done_marker_seen: false,
            rejected_unknown: false,
            usage: None,
            service_tier: None,
            completed_output: None,
            deepseek_responses,
        }
    }

    fn process_frame(
        &mut self,
        attempt_id: &ModelAttemptId,
        frame: NativeSseFrame,
    ) -> Result<(), ProviderAdapterError> {
        let Self {
            events,
            items,
            response_id,
            last_sequence,
            explicit_terminal,
            completion_seen,
            done_marker_seen,
            rejected_unknown,
            usage,
            service_tier,
            completed_output,
            deepseek_responses,
        } = self;
        let value = frame.value;
        if value.as_str() == Some("[DONE]") {
            if !*done_marker_seen
                && (*completion_seen || explicit_terminal.is_some())
                && frame.event.is_none()
            {
                *done_marker_seen = true;
                return Ok(());
            }
            return Err(ProviderAdapterError::new(
                "OpenAI DONE marker precedes response completion",
            ));
        }
        let event_type = value
            .get("type")
            .and_then(|value| value.as_str())
            .ok_or_else(|| ProviderAdapterError::new("OpenAI event has no type"))?;
        if frame
            .event
            .as_deref()
            .is_some_and(|event| event != event_type)
        {
            return Err(ProviderAdapterError::new(
                "OpenAI SSE event name does not match its JSON type",
            ));
        }
        validate_sequence(&value, last_sequence)?;
        if explicit_terminal.is_some() || *completion_seen {
            return Err(ProviderAdapterError::new(
                "OpenAI lifecycle event follows a terminal response event",
            ));
        }
        match event_type {
            "response.created" => {
                if response_id.is_some() {
                    return Err(ProviderAdapterError::new(
                        "OpenAI response identity was created more than once",
                    ));
                }
                let observed = response_identity(&value)?;
                validate_response_created(&value)?;
                *response_id = Some(observed.to_owned());
            }
            "response.in_progress" => {
                validate_response_identity(&value, response_id.as_deref())?;
                validate_response_status(&value, "in_progress")?;
            }
            "response.queued" => {
                validate_response_identity(&value, response_id.as_deref())?;
                validate_response_status(&value, "queued")?;
            }
            "response.output_item.added" => {
                require_response_started(response_id.as_deref())?;
                let output_index =
                    required_u64(value.get("output_index"), "OpenAI output index is missing")?;
                let item = value
                    .get("item")
                    .ok_or_else(|| ProviderAdapterError::new("OpenAI output item is missing"))?;
                let item_id = required_string(item.get("id"), "OpenAI item identity is missing")?;
                if items.iter().any(|existing: &OutputItem| {
                    existing.item_id() == item_id || existing.output_index() == output_index
                }) {
                    return Err(ProviderAdapterError::new(
                        "OpenAI output item identity or index is duplicated",
                    ));
                }
                match item.get("type").and_then(|value| value.as_str()) {
                    Some("message") => {
                        if item.get("role").and_then(|value| value.as_str()) != Some("assistant")
                            || item.get("status").and_then(|value| value.as_str())
                                != Some("in_progress")
                            || !item
                                .get("content")
                                .and_then(|value| value.as_array())
                                .is_some_and(Vec::is_empty)
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI added message item has an invalid assistant shape",
                            ));
                        }
                        let assistant_item_id =
                            AssistantItemId::new(item_id.clone()).map_err(|_| {
                                ProviderAdapterError::new(
                                    "OpenAI assistant item identity is invalid",
                                )
                            })?;
                        events.push(ProviderEvent::AssistantItemStarted {
                            attempt_id: attempt_id.clone(),
                            assistant_item_id: assistant_item_id.clone(),
                        });
                        items.push(OutputItem::Message {
                            item_id,
                            output_index,
                            assistant_item_id,
                            content: None,
                            done: false,
                            incomplete: false,
                            done_metadata: None,
                        });
                    }
                    Some("function_call") => {
                        validate_optional_item_status(item, "in_progress")?;
                        validate_direct_function_call(item)?;
                        let call_id = ToolCallId::new(required_string(
                            item.get("call_id"),
                            "OpenAI Tool call identity is missing",
                        )?)
                        .map_err(|_| {
                            ProviderAdapterError::new("OpenAI Tool call identity is invalid")
                        })?;
                        let name =
                            required_string(item.get("name"), "OpenAI Tool call name is missing")?;
                        if *deepseek_responses
                            && !crate::request::provider_tool_name_is_wire_safe(&name)
                        {
                            // A non-portable name would change during native replay.
                            // Keep parsing the response to collect its final usage.
                            *rejected_unknown = true;
                            events.push(rejected_diagnostic(attempt_id, "function_call.name")?);
                        }
                        if item.get("arguments").and_then(|value| value.as_str()) != Some("") {
                            return Err(ProviderAdapterError::new(
                                "OpenAI added Tool call has non-empty or missing arguments",
                            ));
                        }
                        if items.iter().any(|existing| {
                                matches!(existing, OutputItem::FunctionCall { call_id: existing, .. } if existing == &call_id)
                            }) {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI Tool call identity is duplicated",
                                ));
                            }
                        events.push(ProviderEvent::ToolCallStarted {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: call_id.clone(),
                            name: name.clone(),
                        });
                        items.push(OutputItem::FunctionCall {
                            item_id,
                            output_index,
                            call_id,
                            name,
                            arguments: String::new(),
                            arguments_done: false,
                            done: false,
                            incomplete: false,
                        });
                    }
                    Some("reasoning") => {
                        validate_optional_item_status(item, "in_progress")?;
                        validate_reasoning_item(item, *deepseek_responses)?;
                        items.push(OutputItem::Reasoning {
                            item_id,
                            output_index,
                            summary: completed_opaque_reasoning_text(reasoning_summary_text(
                                item,
                                *deepseek_responses,
                            )?),
                            content: completed_opaque_reasoning_text(reasoning_content_text(item)?),
                            done: false,
                            incomplete: false,
                            done_metadata: None,
                        });
                    }
                    _ => {
                        *rejected_unknown = true;
                        events.push(rejected_diagnostic(attempt_id, "output_item.added")?);
                    }
                }
            }
            "response.content_part.added" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                let part = value
                    .get("part")
                    .ok_or_else(|| ProviderAdapterError::new("OpenAI content part is missing"))?;
                match find_item_mut(items, &item_id, output_index)? {
                    OutputItem::Message { content, done, .. } => {
                        if *done || content.is_some() {
                            return Err(ProviderAdapterError::new(
                                "OpenAI message content part is duplicated or follows completion",
                            ));
                        }
                        *content = Some(match part.get("type").and_then(|value| value.as_str()) {
                            Some("output_text")
                                if part.get("text").and_then(|value| value.as_str())
                                    == Some("") =>
                            {
                                MessageContent::OutputText {
                                    text: String::new(),
                                    text_done: false,
                                    part_done: false,
                                }
                            }
                            Some("refusal")
                                if part
                                    .get("refusal")
                                    .and_then(|value| value.as_str())
                                    .is_some() =>
                            {
                                MessageContent::Refusal {
                                    refusal_done: false,
                                    part_done: false,
                                }
                            }
                            _ => {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI content part has an unsupported shape",
                                ));
                            }
                        });
                    }
                    OutputItem::Reasoning { content, done, .. } => {
                        if *done || content.is_some() {
                            return Err(ProviderAdapterError::new(
                                "OpenAI reasoning content part is duplicated or follows completion",
                            ));
                        }
                        if part.get("type").and_then(|value| value.as_str())
                            != Some("reasoning_text")
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI reasoning content part has an unsupported shape",
                            ));
                        }
                        *content = Some(OpaqueReasoningText {
                            text: required_string_allow_empty(
                                part.get("text"),
                                "OpenAI reasoning content text is missing",
                            )?,
                            text_done: false,
                            part_done: false,
                        });
                    }
                    OutputItem::FunctionCall { .. } => {
                        return Err(ProviderAdapterError::new(
                            "OpenAI content part does not target a content-bearing item",
                        ));
                    }
                }
            }
            "response.output_text.delta" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                let fragment = required_string(value.get("delta"), "OpenAI text delta is missing")?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Message {
                    assistant_item_id,
                    content:
                        Some(MessageContent::OutputText {
                            text,
                            text_done,
                            part_done,
                        }),
                    done,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI text delta does not target a message item",
                    ));
                };
                if *done || *text_done || *part_done {
                    return Err(ProviderAdapterError::new(
                        "OpenAI text delta follows output item completion",
                    ));
                }
                text.push_str(&fragment);
                events.push(ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    fragment,
                });
            }
            "response.output_text.done" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                let final_text = required_string_allow_empty(
                    value.get("text"),
                    "OpenAI completed output text is missing",
                )?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Message {
                    content:
                        Some(MessageContent::OutputText {
                            text,
                            text_done,
                            part_done,
                        }),
                    done,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI text completion does not target an open message item",
                    ));
                };
                if *done || *text_done || *part_done || *text != final_text {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed output text does not match accumulated deltas",
                    ));
                }
                *text_done = true;
            }
            "response.refusal.delta" | "response.refusal.done" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Message {
                    content:
                        Some(MessageContent::Refusal {
                            refusal_done,
                            part_done,
                        }),
                    done,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI refusal does not target a message item",
                    ));
                };
                if *done || *part_done || (event_type.ends_with(".delta") && *refusal_done) {
                    return Err(ProviderAdapterError::new(
                        "OpenAI refusal follows output item completion",
                    ));
                }
                let field = if event_type.ends_with(".delta") {
                    "delta"
                } else {
                    "refusal"
                };
                required_string(value.get(field), "OpenAI refusal content is missing")?;
                if event_type.ends_with(".done") {
                    if *refusal_done {
                        return Err(ProviderAdapterError::new(
                            "OpenAI refusal completion was emitted more than once",
                        ));
                    }
                    *refusal_done = true;
                }
            }
            "response.function_call_arguments.delta" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                let fragment =
                    required_string(value.get("delta"), "OpenAI argument delta is missing")?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::FunctionCall {
                    arguments,
                    arguments_done,
                    done,
                    call_id,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI argument delta does not target a function item",
                    ));
                };
                if *arguments_done || *done {
                    return Err(ProviderAdapterError::new(
                        "OpenAI argument delta follows function argument completion",
                    ));
                }
                arguments.push_str(&fragment);
                events.push(ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id.clone(),
                    fragment,
                });
            }
            "response.function_call_arguments.done" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                let final_arguments = required_string_allow_empty(
                    value.get("arguments"),
                    "OpenAI final arguments are missing",
                )?;
                let final_name = value
                    .get("name")
                    .map(|value| required_string(Some(value), "OpenAI final Tool name is invalid"))
                    .transpose()?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::FunctionCall {
                    arguments,
                    arguments_done,
                    done,
                    name,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI final arguments do not target a function item",
                    ));
                };
                if *arguments_done
                    || *done
                    || final_name
                        .as_ref()
                        .is_some_and(|final_name| name != final_name)
                    || (!arguments.is_empty() && *arguments != final_arguments)
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI final arguments do not match the started function item",
                    ));
                }
                // The argument stream can end mid-JSON when the output item is incomplete.
                *arguments = final_arguments;
                *arguments_done = true;
            }
            "response.reasoning_summary_part.added" => {
                if *deepseek_responses {
                    return Err(ProviderAdapterError::new(
                        "DeepSeek Responses does not support reasoning summaries",
                    ));
                }
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_summary_index(&value)?;
                let part = value.get("part").ok_or_else(|| {
                    ProviderAdapterError::new("OpenAI reasoning summary part is missing")
                })?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Reasoning { summary, done, .. } = item else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI reasoning summary does not target an open reasoning item",
                    ));
                };
                if *done
                    || summary.is_some()
                    || part.get("type").and_then(|value| value.as_str()) != Some("summary_text")
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI reasoning summary part has an invalid lifecycle",
                    ));
                }
                *summary = Some(OpaqueReasoningText {
                    text: required_string_allow_empty(
                        part.get("text"),
                        "OpenAI reasoning summary text is missing",
                    )?,
                    text_done: false,
                    part_done: false,
                });
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_summary_text.done" => {
                if *deepseek_responses {
                    return Err(ProviderAdapterError::new(
                        "DeepSeek Responses does not support reasoning summaries",
                    ));
                }
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_summary_index(&value)?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Reasoning {
                    summary:
                        Some(OpaqueReasoningText {
                            text,
                            text_done,
                            part_done,
                        }),
                    done,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI reasoning summary text does not target an open reasoning item",
                    ));
                };
                if *done || *text_done || *part_done {
                    return Err(ProviderAdapterError::new(
                        "OpenAI reasoning summary text follows summary completion",
                    ));
                }
                if event_type.ends_with(".delta") {
                    text.push_str(&required_string_allow_empty(
                        value.get("delta"),
                        "OpenAI reasoning summary delta is missing",
                    )?);
                } else {
                    let final_text = required_string_allow_empty(
                        value.get("text"),
                        "OpenAI completed reasoning summary is missing",
                    )?;
                    if *text != final_text {
                        return Err(ProviderAdapterError::new(
                            "OpenAI completed reasoning summary does not match its deltas",
                        ));
                    }
                    *text_done = true;
                }
            }
            "response.reasoning_summary_part.done" => {
                if *deepseek_responses {
                    return Err(ProviderAdapterError::new(
                        "DeepSeek Responses does not support reasoning summaries",
                    ));
                }
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_summary_index(&value)?;
                let completed = value.get("part").ok_or_else(|| {
                    ProviderAdapterError::new("OpenAI completed reasoning summary is missing")
                })?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Reasoning {
                    summary:
                        Some(OpaqueReasoningText {
                            text,
                            text_done,
                            part_done,
                        }),
                    done,
                    incomplete,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed reasoning summary does not target an open item",
                    ));
                };
                let status = match value.get("status") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(status)) if status == "incomplete" => {
                        Some(status.as_str())
                    }
                    Some(_) => {
                        return Err(ProviderAdapterError::new(
                            "OpenAI reasoning summary completion status is invalid",
                        ));
                    }
                };
                if *done
                    || *part_done
                    || completed.get("type").and_then(|value| value.as_str())
                        != Some("summary_text")
                    || completed.get("text").and_then(|value| value.as_str()) != Some(text.as_str())
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed reasoning summary does not match its lifecycle",
                    ));
                }
                if status == Some("incomplete") {
                    *part_done = true;
                    *incomplete = true;
                    return Ok(());
                }
                if !*text_done {
                    return Err(ProviderAdapterError::new(
                        "OpenAI completed reasoning summary is missing its text completion",
                    ));
                }
                *part_done = true;
            }
            "response.reasoning_text.delta" | "response.reasoning_text.done" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                let item = find_item_mut(items, &item_id, output_index)?;
                let OutputItem::Reasoning {
                    content:
                        Some(OpaqueReasoningText {
                            text,
                            text_done,
                            part_done,
                        }),
                    done,
                    ..
                } = item
                else {
                    return Err(ProviderAdapterError::new(
                        "OpenAI reasoning text does not target an open reasoning item",
                    ));
                };
                if *done || *text_done || *part_done {
                    return Err(ProviderAdapterError::new(
                        "OpenAI reasoning text follows reasoning completion",
                    ));
                }
                if event_type.ends_with(".delta") {
                    text.push_str(&required_string_allow_empty(
                        value.get("delta"),
                        "OpenAI reasoning text delta is missing",
                    )?);
                } else {
                    let final_text = required_string_allow_empty(
                        value.get("text"),
                        "OpenAI completed reasoning text is missing",
                    )?;
                    if *text != final_text {
                        return Err(ProviderAdapterError::new(
                            "OpenAI completed reasoning text does not match its deltas",
                        ));
                    }
                    *text_done = true;
                }
            }
            "response.content_part.done" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                let completed = value.get("part").ok_or_else(|| {
                    ProviderAdapterError::new("OpenAI completed content part is missing")
                })?;
                match find_item_mut(items, &item_id, output_index)? {
                    OutputItem::Message { content, done, .. } => {
                        if *done {
                            return Err(ProviderAdapterError::new(
                                "OpenAI content part completion follows message completion",
                            ));
                        }
                        match content {
                            Some(MessageContent::OutputText {
                                text,
                                text_done,
                                part_done,
                            }) if completed.get("type").and_then(|value| value.as_str())
                                == Some("output_text")
                                && completed.get("text").and_then(|value| value.as_str())
                                    == Some(text.as_str())
                                && *text_done
                                && !*part_done =>
                            {
                                *part_done = true;
                            }
                            Some(MessageContent::Refusal {
                                refusal_done,
                                part_done,
                            }) if completed.get("type").and_then(|value| value.as_str())
                                == Some("refusal")
                                && completed
                                    .get("refusal")
                                    .and_then(|value| value.as_str())
                                    .is_some()
                                && *refusal_done
                                && !*part_done =>
                            {
                                *part_done = true;
                            }
                            _ => {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI completed content part does not match its lifecycle",
                                ));
                            }
                        }
                    }
                    OutputItem::Reasoning {
                        content:
                            Some(OpaqueReasoningText {
                                text,
                                text_done,
                                part_done,
                            }),
                        done,
                        ..
                    } if !*done
                        && completed.get("type").and_then(|value| value.as_str())
                            == Some("reasoning_text")
                        && completed.get("text").and_then(|value| value.as_str())
                            == Some(text.as_str())
                        && *text_done
                        && !*part_done =>
                    {
                        *part_done = true;
                    }
                    _ => {
                        return Err(ProviderAdapterError::new(
                            "OpenAI completed content part does not match its lifecycle",
                        ));
                    }
                }
            }
            "response.output_item.done" => {
                let output_index =
                    required_u64(value.get("output_index"), "OpenAI output index is missing")?;
                let completed = value
                    .get("item")
                    .ok_or_else(|| ProviderAdapterError::new("OpenAI output item is missing"))?;
                let item_id = required_string(
                    completed.get("id"),
                    "OpenAI completed item identity is missing",
                )?;
                let item = find_item_mut(items, &item_id, output_index)?;
                match item {
                    OutputItem::Message {
                        content,
                        done,
                        incomplete,
                        ..
                    } => {
                        if completed.get("status").and_then(|value| value.as_str())
                            == Some("incomplete")
                        {
                            if completed.get("type").and_then(|value| value.as_str())
                                != Some("message")
                                || completed.get("role").and_then(|value| value.as_str())
                                    != Some("assistant")
                                || completed
                                    .get("content")
                                    .and_then(|value| value.as_array())
                                    .is_none()
                                || *done
                            {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI incomplete message item does not match its start",
                                ));
                            }
                            *done = true;
                            *incomplete = true;
                            return Ok(());
                        }
                        if completed.get("type").and_then(|value| value.as_str()) != Some("message")
                            || completed.get("role").and_then(|value| value.as_str())
                                != Some("assistant")
                            || completed.get("status").and_then(|value| value.as_str())
                                != Some("completed")
                            || *done
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI completed message item does not match its start",
                            ));
                        }
                        let completed_parts = completed
                            .get("content")
                            .and_then(|value| value.as_array())
                            .filter(|parts| parts.len() == 1)
                            .ok_or_else(|| {
                                ProviderAdapterError::new(
                                    "OpenAI completed message has no exact content part",
                                )
                            })?;
                        let completed_part = &completed_parts[0];
                        match content {
                            Some(MessageContent::OutputText {
                                text,
                                text_done,
                                part_done,
                            }) if *text_done
                                && *part_done
                                && completed_part.get("type").and_then(|value| value.as_str())
                                    == Some("output_text")
                                && completed_part.get("text").and_then(|value| value.as_str())
                                    == Some(text.as_str()) => {}
                            Some(MessageContent::Refusal {
                                refusal_done,
                                part_done,
                            }) if *refusal_done
                                && *part_done
                                && completed_part.get("type").and_then(|value| value.as_str())
                                    == Some("refusal")
                                && completed_part
                                    .get("refusal")
                                    .and_then(|value| value.as_str())
                                    .is_some() => {}
                            _ => {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI completed message content does not match its lifecycle",
                                ));
                            }
                        }
                        *done = true;
                    }
                    OutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        arguments_done,
                        done,
                        incomplete,
                        ..
                    } => {
                        if completed.get("status").and_then(|value| value.as_str())
                            == Some("incomplete")
                        {
                            validate_direct_function_call(completed)?;
                            if completed.get("type").and_then(|value| value.as_str())
                                != Some("function_call")
                                || completed.get("call_id").and_then(|value| value.as_str())
                                    != Some(call_id.as_str())
                                || completed.get("name").and_then(|value| value.as_str())
                                    != Some(name.as_str())
                                || completed
                                    .get("arguments")
                                    .and_then(|value| value.as_str())
                                    .is_none()
                                || *done
                            {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI incomplete function item does not match its start",
                                ));
                            }
                            *done = true;
                            *incomplete = true;
                            return Ok(());
                        }
                        validate_optional_item_status(completed, "completed")?;
                        validate_direct_function_call(completed)?;
                        let completed_call_id = ToolCallId::new(required_string(
                            completed.get("call_id"),
                            "OpenAI completed Tool call identity is missing",
                        )?)
                        .map_err(|_| {
                            ProviderAdapterError::new(
                                "OpenAI completed Tool call identity is invalid",
                            )
                        })?;
                        let completed_name = required_string(
                            completed.get("name"),
                            "OpenAI completed Tool name is missing",
                        )?;
                        let completed_arguments = required_string(
                            completed.get("arguments"),
                            "OpenAI completed Tool arguments are missing",
                        )?;
                        if completed.get("type").and_then(|value| value.as_str())
                            != Some("function_call")
                            || &completed_call_id != call_id
                            || &completed_name != name
                            || &completed_arguments != arguments
                            || !*arguments_done
                            || *done
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI completed function item does not match its start",
                            ));
                        }
                        let parsed: serde_json::Value = serde_json::from_str(&completed_arguments)
                            .map_err(|_| {
                                ProviderAdapterError::new(
                                    "OpenAI Tool arguments are not valid JSON",
                                )
                            })?;
                        if !parsed.is_object() {
                            return Err(ProviderAdapterError::new(
                                "OpenAI Tool arguments are not a JSON object",
                            ));
                        }
                        events.push(ProviderEvent::ToolCallFinalized {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: completed_call_id,
                            arguments: completed_arguments,
                        });
                        *done = true;
                    }
                    OutputItem::Reasoning {
                        summary,
                        content,
                        done,
                        incomplete,
                        ..
                    } => {
                        if completed.get("status").and_then(|value| value.as_str())
                            == Some("incomplete")
                        {
                            validate_reasoning_item(completed, *deepseek_responses)?;
                            if *done {
                                return Err(ProviderAdapterError::new(
                                    "OpenAI incomplete reasoning item was already closed",
                                ));
                            }
                            *done = true;
                            *incomplete = true;
                            return Ok(());
                        }
                        validate_optional_item_status(completed, "completed")?;
                        validate_reasoning_item(completed, *deepseek_responses)?;
                        if completed.get("type").and_then(|value| value.as_str())
                            != Some("reasoning")
                            || !reasoning_summary_matches(
                                completed,
                                summary.as_ref(),
                                *deepseek_responses,
                            )?
                            || !reasoning_content_matches(completed, content.as_ref())?
                            || *done
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI completed reasoning item does not match its start",
                            ));
                        }
                        *done = true;
                    }
                }
                record_done_metadata(find_item_mut(items, &item_id, output_index)?, completed)?;
            }
            "response.output_text.annotation.added" => {
                let (item_id, output_index) = event_item_identity(&value)?;
                require_primary_content_index(&value)?;
                if !matches!(
                    find_item(items, &item_id, output_index)?,
                    OutputItem::Message {
                        content: Some(MessageContent::OutputText {
                            part_done: false,
                            ..
                        }),
                        done: false,
                        ..
                    }
                ) || value
                    .get("annotation_index")
                    .and_then(|value| value.as_u64())
                    .is_none()
                    || value
                        .get("annotation")
                        .and_then(|value| value.as_object())
                        .and_then(|annotation| annotation.get("type"))
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.is_empty())
                        .is_none()
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI annotation does not target an open message item",
                    ));
                }
                events.push(optional_diagnostic(
                    attempt_id,
                    "response.output_text.annotation.added",
                )?);
            }
            "response.completed" => {
                validate_response_identity(&value, response_id.as_deref())?;
                validate_response_status(&value, "completed")?;
                validate_completed_response_details(&value)?;
                validate_terminal_output(&value, items, *deepseek_responses)?;
                if !*deepseek_responses {
                    *service_tier = response_service_tier(&value)?;
                }
                *completed_output = Some(
                    value
                        .pointer("/response/output")
                        .and_then(|output| output.as_array())
                        .expect("validated OpenAI completed output is an array")
                        .clone(),
                );
                *completion_seen = true;
                *usage = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .and_then(openai_usage)
                    .transpose()?;
            }
            "response.incomplete" => {
                validate_response_identity(&value, response_id.as_deref())?;
                validate_response_status(&value, "incomplete")?;
                if !*deepseek_responses {
                    *service_tier = response_service_tier(&value)?;
                }
                *usage = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .and_then(openai_usage)
                    .transpose()?;
                let reason = value
                    .pointer("/response/incomplete_details/reason")
                    .and_then(serde_json::Value::as_str);
                *explicit_terminal = Some(
                    match reason {
                        Some("max_output_tokens") => {
                            events.retain(|event| {
                                matches!(
                                    event,
                                    ProviderEvent::AssistantItemStarted { .. }
                                        | ProviderEvent::AssistantTextDelta { .. }
                                        | ProviderEvent::DiagnosticObserved { .. }
                                )
                            });
                            ProviderTerminal::incomplete("OpenAI response reached the output limit")
                        }
                        Some("content_filter") => {
                            discard_provisional_output(events);
                            Ok(classified_failure("content_filter"))
                        }
                        _ => {
                            discard_provisional_output(events);
                            ProviderTerminal::incomplete("OpenAI response was incomplete")
                        }
                    }
                    .map_err(|_| ProviderAdapterError::new("invalid incomplete reason"))?,
                );
            }
            "response.failed" => {
                validate_response_identity(&value, response_id.as_deref())?;
                validate_response_status(&value, "failed")?;
                if !*deepseek_responses {
                    *service_tier = response_service_tier(&value)?;
                }
                *usage = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .and_then(openai_usage)
                    .transpose()?;
                discard_provisional_output(events);
                *explicit_terminal = Some(responses_failure(&value["response"]["error"], &value));
            }
            "error" => {
                let error = value.get("error").unwrap_or(&value);
                if let Some(code) = error.get("code").filter(|code| !code.is_null()) {
                    required_string(Some(code), "OpenAI stream error code is invalid")?;
                }
                required_string(
                    error.get("message"),
                    "OpenAI stream error message is missing",
                )?;
                discard_provisional_output(events);
                *explicit_terminal = Some(responses_failure(error, &value));
            }
            unknown => {
                *rejected_unknown = true;
                events.push(rejected_diagnostic(attempt_id, unknown)?);
            }
        }
        Ok(())
    }

    fn drain_events(&mut self) -> Vec<ProviderEvent> {
        std::mem::take(&mut self.events)
    }

    fn finish(
        self,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        transport_end: NativeTransportEnd,
        malformed_tail: bool,
        retain_native_output: bool,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let Self {
            mut events,
            items,
            explicit_terminal,
            completion_seen,
            rejected_unknown,
            usage,
            service_tier,
            completed_output,
            ..
        } = self;
        if let Some(usage) = usage {
            events.push(ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage,
            });
        }
        let lifecycle_complete = !items.is_empty() && items.iter().all(OutputItem::done);
        let clean_terminal_body = transport_end == NativeTransportEnd::CleanEof && !malformed_tail;
        let refusal_seen = items.iter().any(|item| {
            matches!(
                item,
                OutputItem::Message {
                    content: Some(MessageContent::Refusal { .. }),
                    ..
                }
            )
        });
        let (terminal, confirmed_response) = if rejected_unknown {
            crate::common::discard_unfinished_tools(&mut events);
            (classified_failure("unsupported_lifecycle"), false)
        } else if let Some(terminal) = explicit_terminal {
            (terminal, true)
        } else if completion_seen && lifecycle_complete && refusal_seen && clean_terminal_body {
            for item in &items {
                if let OutputItem::Message {
                    assistant_item_id, ..
                } = item
                {
                    events.push(ProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: assistant_item_id.clone(),
                    });
                }
            }
            (
                ProviderTerminal::refused("OpenAI response contained a refusal")
                    .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))?,
                true,
            )
        } else if completion_seen && lifecycle_complete && clean_terminal_body {
            let mut messages = items.iter().filter_map(|item| match item {
                    OutputItem::Message { assistant_item_id, done_metadata, .. } => Some((
                        assistant_item_id.clone(),
                        matches!(done_metadata, Some(DoneMetadata::Message {phase: Some(phase)}) if phase == "commentary"),
                    )),
                    _ => None,
                }).collect::<Vec<_>>();
            let carrier_item_id = if let Some((id, _)) = messages.first() {
                id.clone()
            } else {
                let id = AssistantItemId::new(format!("{}-openai-carrier", attempt_id.as_str()))
                    .expect("non-empty attempt identity forms a hidden carrier identity");
                events.push(ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: id.clone(),
                });
                messages.push((id.clone(), false));
                id
            };
            let output = completed_output.ok_or_else(|| {
                ProviderAdapterError::new("OpenAI completed response has no replayable output")
            })?;
            if retain_native_output {
                events.push(assistant_continuation_event(
                    target,
                    attempt_id,
                    &carrier_item_id,
                    encode_continuation(attempt_id.as_str(), &carrier_item_id, output)?,
                ));
            }
            let mut accepted_assistant_item_ids = Vec::with_capacity(messages.len());
            for (assistant_item_id, commentary) in messages {
                accepted_assistant_item_ids.push(assistant_item_id.clone());
                events.push(if commentary {
                    ProviderEvent::AssistantCommentaryFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id,
                    }
                } else {
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id,
                    }
                });
            }
            events.push(ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: accepted_assistant_item_ids,
                tool_call_ids: items
                    .iter()
                    .filter_map(|item| match item {
                        OutputItem::FunctionCall { call_id, .. } => Some(call_id.clone()),
                        _ => None,
                    })
                    .collect(),
            });
            (ProviderTerminal::completed(), true)
        } else {
            (terminal_for_missing_proof(transport_end), false)
        };
        let terminal = match (confirmed_response, service_tier) {
            (true, Some(tier)) => terminal.with_service_tier(tier),
            _ => terminal,
        };
        events.push(ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        });
        events.push(ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal,
        });
        Ok(events)
    }
}

struct OpenAiLivePreview {
    attempt_id: ModelAttemptId,
    decoder: NativeSseDecoder,
    state: OpenAiNormalizationState,
    tool_names: Option<ProviderToolNameMap>,
    next_chunk: usize,
    failed: bool,
}

impl OpenAiLivePreview {
    fn new(
        attempt_id: &ModelAttemptId,
        tool_names: Option<ProviderToolNameMap>,
        deepseek_responses: bool,
    ) -> Self {
        Self {
            attempt_id: attempt_id.clone(),
            decoder: NativeSseDecoder::new(),
            state: OpenAiNormalizationState::new(deepseek_responses),
            tool_names,
            next_chunk: 0,
            failed: false,
        }
    }
}

impl NativeProviderLivePreview for OpenAiLivePreview {
    fn push(&mut self, chunks: &[Vec<u8>]) -> Option<Vec<ProviderEvent>> {
        if self.failed {
            return Some(Vec::new());
        }
        let mut events = Vec::new();
        for chunk in &chunks[self.next_chunk..] {
            let frames = match self.decoder.push(chunk) {
                Ok(frames) => frames,
                Err(_) => {
                    self.failed = true;
                    return Some(Vec::new());
                }
            };
            for frame in frames {
                if self.state.process_frame(&self.attempt_id, frame).is_err() {
                    self.failed = true;
                    return Some(Vec::new());
                }
            }
            let mut new_events = self.state.drain_events();
            if let Some(names) = &self.tool_names {
                canonicalize_tool_call_names(&mut new_events, names);
            }
            events.append(&mut new_events);
        }
        self.next_chunk = chunks.len();
        Some(events)
    }
}
