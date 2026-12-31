use crate::anthropic_parts::encode_continuation;
use crate::common::{
    NativeProviderAdapter, NativeProviderLivePreview, NativeReasoningEffort, NativeSseDecoder,
    NativeSseFrame, NativeTransportEnd, ProviderAdapterError, ReportedModel,
    assistant_continuation_event, classified_failure, parse_sse_frames, protocol_failure_events,
    protocol_failure_events_with_detail, require_target, terminal_for_missing_proof,
};
use crate::context_budget::ProviderContextBudgetConsumer;
use crate::request::{
    EncodedProviderRequest, ProviderToolDefinition, ProviderToolNameMap, anthropic_messages_value,
    encode_json_request, request_context, sealed::NativeProviderRequestEncoder,
};
use codepursuit_core::{
    AssistantContinuation, ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderEvent,
    ProviderRequest, ProviderSpeed, ProviderTargetV1, ProviderTerminal, ProviderUsage,
    UsageFinality, UsageSource,
};
use codepursuit_protocol::{AssistantItemId, ModelAttemptId, ToolCallId};
use std::collections::HashSet;

pub const ANTHROPIC_DEFAULT_OUTPUT_TOKENS: u32 = 32_000;

/// Returns whether an accepted Anthropic carrier includes signed native
/// thinking that a local context summary could invalidate.
pub fn anthropic_continuation_contains_thinking(
    continuation: &AssistantContinuation,
) -> Result<bool, ProviderAdapterError> {
    let decoded = crate::anthropic_parts::decode_continuation(continuation.as_str())?;
    Ok(decoded.content.iter().any(|block| {
        matches!(
            block.get("type").and_then(serde_json::Value::as_str),
            Some("thinking" | "redacted_thinking")
        )
    }))
}

/// Returns whether an accepted Anthropic carrier has tool uses whose results
/// must be sent in a later assistant continuation.
pub fn anthropic_continuation_requires_tool_results(
    continuation: &AssistantContinuation,
) -> Result<bool, ProviderAdapterError> {
    Ok(
        !crate::anthropic_parts::decode_continuation(continuation.as_str())?
            .tool_uses
            .is_empty(),
    )
}

/// The lifetime of an Anthropic Messages automatic prompt cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicPromptCache {
    FiveMinutes,
    OneHour,
}

impl AnthropicPromptCache {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }
}

/// Anthropic's native thinking controls are interpreted and encoded by this
/// adapter. Core and Storage retain only the selected mode and budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnthropicThinking {
    Adaptive,
    Enabled { budget_tokens: u32 },
}

impl AnthropicThinking {
    pub fn enabled(budget_tokens: u32) -> Result<Self, ProviderAdapterError> {
        if budget_tokens < 1024 {
            return Err(ProviderAdapterError::new(
                "Anthropic thinking budget must be at least 1024 tokens",
            ));
        }
        Ok(Self::Enabled { budget_tokens })
    }

    pub fn validate_for_output(&self, max_output_tokens: u32) -> Result<(), ProviderAdapterError> {
        match self {
            Self::Adaptive => Ok(()),
            Self::Enabled { budget_tokens }
                if *budget_tokens >= 1024 && *budget_tokens < max_output_tokens =>
            {
                Ok(())
            }
            Self::Enabled { .. } => Err(ProviderAdapterError::new(
                "Anthropic thinking budget must be at least 1024 and below max_tokens",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ContentBlock {
    Text {
        index: u64,
        stopped: bool,
    },
    HiddenReasoning {
        index: u64,
        stopped: bool,
    },
    Unsupported {
        index: u64,
        stopped: bool,
    },
    RejectedTool {
        index: u64,
        id: ToolCallId,
        stopped: bool,
    },
    Tool {
        index: u64,
        id: ToolCallId,
        arguments: String,
        wire_name: String,
        canonical_name: String,
        stopped: bool,
    },
}

impl ContentBlock {
    fn index(&self) -> u64 {
        match self {
            Self::Text { index, .. }
            | Self::HiddenReasoning { index, .. }
            | Self::Unsupported { index, .. }
            | Self::RejectedTool { index, .. }
            | Self::Tool { index, .. } => *index,
        }
    }

    fn stopped(&self) -> bool {
        match self {
            Self::Text { stopped, .. }
            | Self::HiddenReasoning { stopped, .. }
            | Self::Unsupported { stopped, .. }
            | Self::RejectedTool { stopped, .. }
            | Self::Tool { stopped, .. } => *stopped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicMessagesAdapter {
    target: ProviderTargetV1,
    tools: Vec<ProviderToolDefinition>,
    reasoning_effort: Option<NativeReasoningEffort>,
    thinking: Option<AnthropicThinking>,
    prompt_cache: Option<AnthropicPromptCache>,
    speed: Option<ProviderSpeed>,
}

impl AnthropicMessagesAdapter {
    pub fn new(target: ProviderTargetV1) -> Result<Self, ProviderAdapterError> {
        require_target(&target, "anthropic", "messages")?;
        Ok(Self {
            target,
            tools: Vec::new(),
            reasoning_effort: None,
            thinking: None,
            prompt_cache: None,
            speed: None,
        })
    }

    pub fn tools(mut self, tools: Vec<ProviderToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    pub fn prompt_cache(mut self, prompt_cache: Option<AnthropicPromptCache>) -> Self {
        self.prompt_cache = prompt_cache;
        self
    }
}

impl AnthropicMessagesAdapter {
    pub(crate) fn request_value(
        &self,
        context: &codepursuit_core::CompiledContext,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<serde_json::Value, ProviderAdapterError> {
        let mut value = anthropic_messages_value(
            &self.target,
            &self.tools,
            context,
            self.reasoning_effort.as_ref(),
            self.thinking.as_ref(),
            self.speed.as_ref(),
            Some(max_output_tokens.unwrap_or(crate::request::CODING_OUTPUT_TOKENS)),
        )?;
        if let Some(prompt_cache) = self.prompt_cache {
            value["cache_control"] =
                serde_json::json!({"type":"ephemeral", "ttl":prompt_cache.as_str()});
        }
        Ok(value)
    }

    pub(crate) fn target(&self) -> &ProviderTargetV1 {
        &self.target
    }

    fn normalize_checked(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let (frames, malformed_tail) = parse_sse_frames(chunks, transport_end)?;
        let mut state = AnthropicNormalizationState::new(self)?;
        for frame in frames {
            state.process_frame(attempt_id, frame)?;
        }
        let reported = state.reported.clone();
        let snapshot = reported.verified_snapshot(&self.target);
        let source = snapshot.as_ref().unwrap_or(&self.target);
        let events = state.finish(source, attempt_id, transport_end, malformed_tail)?;
        Ok(reported.attach(&self.target, events))
    }
}

struct AnthropicNormalizationState {
    target_model: String,
    snapshot: Option<&'static str>,
    reported: ReportedModel,
    tool_names: ProviderToolNameMap,
    events: Vec<ProviderEvent>,
    blocks: Vec<ContentBlock>,
    native_content: Vec<(u64, serde_json::Value)>,
    assistant_item: Option<AssistantItemId>,
    message_id: Option<String>,
    message_stop: bool,
    stop_reason: Option<String>,
    explicit_terminal: Option<ProviderTerminal>,
    rejected_unknown: bool,
    opaque_state_seen: bool,
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    actual_speed: Option<ProviderSpeed>,
    output_closed: bool,
    observed_transformations: HashSet<String>,
}

impl AnthropicNormalizationState {
    fn new(adapter: &AnthropicMessagesAdapter) -> Result<Self, ProviderAdapterError> {
        Ok(Self {
            target_model: adapter.target.model().as_str().to_owned(),
            snapshot: crate::common::documented_snapshot(&adapter.target),
            reported: ReportedModel::default(),
            tool_names: ProviderToolNameMap::new(&adapter.tools)?,
            events: Vec::new(),
            blocks: Vec::new(),
            native_content: Vec::new(),
            assistant_item: None,
            message_id: None,
            message_stop: false,
            stop_reason: None,
            explicit_terminal: None,
            rejected_unknown: false,
            opaque_state_seen: false,
            input_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            output_tokens: None,
            actual_speed: None,
            output_closed: false,
            observed_transformations: HashSet::new(),
        })
    }

    fn process_frame(
        &mut self,
        attempt_id: &ModelAttemptId,
        frame: NativeSseFrame,
    ) -> Result<(), ProviderAdapterError> {
        let value = frame.value;
        if self.message_stop {
            return Err(ProviderAdapterError::new(
                "Anthropic lifecycle event follows message_stop",
            ));
        }
        let event_type = value
            .get("type")
            .and_then(|value| value.as_str())
            .ok_or_else(|| ProviderAdapterError::new("Anthropic event has no type"))?;
        if frame.event.as_deref() != Some(event_type) {
            return Err(ProviderAdapterError::new(
                "Anthropic SSE event name does not match its JSON type",
            ));
        }
        if self.output_closed && !matches!(event_type, "ping" | "message_stop") {
            return Err(ProviderAdapterError::new(
                "Anthropic output event follows a terminal message delta",
            ));
        }
        match event_type {
            "ping" => {}
            "message_start" => {
                if self.message_id.is_some() {
                    return Err(ProviderAdapterError::new(
                        "Anthropic message started more than once",
                    ));
                }
                let message = value
                    .get("message")
                    .and_then(|value| value.as_object())
                    .ok_or_else(|| {
                        ProviderAdapterError::new("Anthropic started message is missing")
                    })?;
                self.reported
                    .observe(message.get("model").and_then(|value| value.as_str()));
                if message.get("type").and_then(|value| value.as_str()) != Some("message")
                    || message.get("role").and_then(|value| value.as_str()) != Some("assistant")
                    || message
                        .get("model")
                        .and_then(|value| value.as_str())
                        .is_none()
                    || !matches!(message.get("stop_reason"), Some(serde_json::Value::Null))
                    || !matches!(message.get("stop_sequence"), Some(serde_json::Value::Null))
                    || !message
                        .get("content")
                        .and_then(|value| value.as_array())
                        .is_some_and(Vec::is_empty)
                    || message
                        .get("usage")
                        .and_then(|usage| usage.get("input_tokens"))
                        .and_then(|value| value.as_u64())
                        .is_none()
                    || message
                        .get("usage")
                        .and_then(|usage| usage.get("output_tokens"))
                        .and_then(|value| value.as_u64())
                        .is_none()
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic started message shape is invalid",
                    ));
                }
                self.message_id = Some(required_string(
                    message.get("id"),
                    "Anthropic message identity is missing",
                )?);
                self.input_tokens = value
                    .pointer("/message/usage/input_tokens")
                    .and_then(|value| value.as_u64());
                self.cache_creation_input_tokens = optional_usage_counter(
                    message
                        .get("usage")
                        .and_then(|usage| usage.get("cache_creation_input_tokens")),
                    "Anthropic cache creation usage is invalid",
                )?;
                self.cache_read_input_tokens = optional_usage_counter(
                    message
                        .get("usage")
                        .and_then(|usage| usage.get("cache_read_input_tokens")),
                    "Anthropic cache read usage is invalid",
                )?;
                self.actual_speed =
                    usage_speed(message.get("usage").and_then(|usage| usage.get("speed")))?;
                observe_input_transformations(
                    attempt_id,
                    [
                        message.get("input_transformations"),
                        message
                            .get("context_management")
                            .and_then(|value| value.get("input_transformations")),
                    ],
                    &mut self.events,
                    &mut self.observed_transformations,
                )?;
            }
            "content_block_start" => {
                require_message_started(self.message_id.as_deref())?;
                let index = required_index(&value)?;
                if self
                    .blocks
                    .iter()
                    .any(|block: &ContentBlock| block.index() == index)
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic content block index is duplicated",
                    ));
                }
                let block = value.get("content_block").ok_or_else(|| {
                    ProviderAdapterError::new("Anthropic content block is missing")
                })?;
                match block.get("type").and_then(|value| value.as_str()) {
                    Some("tool_use") => {
                        if !block
                            .get("input")
                            .and_then(|value| value.as_object())
                            .is_some_and(serde_json::Map::is_empty)
                        {
                            return Err(ProviderAdapterError::new(
                                "Anthropic started Tool input is not an empty object",
                            ));
                        }
                        let id = ToolCallId::new(required_string(
                            block.get("id"),
                            "Anthropic Tool call identity is missing",
                        )?)
                        .map_err(|_| {
                            ProviderAdapterError::new("Anthropic Tool call identity is invalid")
                        })?;
                        let wire_name = required_string(
                            block.get("name"),
                            "Anthropic Tool call name is missing",
                        )?;
                        if self.blocks.iter().any(|existing| {
                            matches!(existing, ContentBlock::Tool { id: other, .. }
                                | ContentBlock::RejectedTool { id: other, .. } if other == &id)
                        }) {
                            return Err(ProviderAdapterError::new(
                                "Anthropic Tool call identity is duplicated",
                            ));
                        }
                        if !is_direct_tool_caller(block) {
                            // Track the rejected ID and block order until usage is confirmed.
                            self.rejected_unknown = true;
                            self.events.push(rejected_diagnostic(
                                attempt_id,
                                "anthropic_native_protocol_rejected",
                            )?);
                            self.blocks.push(ContentBlock::RejectedTool {
                                index,
                                id,
                                stopped: false,
                            });
                            return Ok(());
                        }
                        let name = self.tool_names.canonical_name(&wire_name).to_owned();
                        self.events.push(ProviderEvent::ToolCallStarted {
                            attempt_id: attempt_id.clone(),
                            tool_call_id: id.clone(),
                            name: name.clone(),
                        });
                        self.blocks.push(ContentBlock::Tool {
                            index,
                            id,
                            wire_name,
                            canonical_name: name,
                            arguments: String::new(),
                            stopped: false,
                        });
                        self.native_content.push((index, block.clone()));
                    }
                    Some("text") => {
                        if block.get("text").and_then(|value| value.as_str()).is_none() {
                            return Err(ProviderAdapterError::new(
                                "Anthropic text block is not reconstructable",
                            ));
                        }
                        let id = ensure_assistant_item(
                            attempt_id,
                            &mut self.assistant_item,
                            &mut self.events,
                        )?;
                        if let Some(text) = block.get("text").and_then(|value| value.as_str())
                            && !text.is_empty()
                        {
                            self.events.push(ProviderEvent::AssistantTextDelta {
                                attempt_id: attempt_id.clone(),
                                assistant_item_id: id,
                                fragment: text.to_owned(),
                            });
                        }
                        self.blocks.push(ContentBlock::Text {
                            index,
                            stopped: false,
                        });
                        self.native_content.push((index, block.clone()));
                    }
                    Some("thinking") => {
                        if block
                            .get("thinking")
                            .and_then(|value| value.as_str())
                            .is_none()
                            || block
                                .get("signature")
                                .is_some_and(|value| value.as_str().is_none())
                        {
                            return Err(ProviderAdapterError::new(
                                "Anthropic thinking block is not reconstructable",
                            ));
                        }
                        self.opaque_state_seen = true;
                        self.blocks.push(ContentBlock::HiddenReasoning {
                            index,
                            stopped: false,
                        });
                        let mut native_block = block.clone();
                        if native_block.get("signature").is_none() {
                            native_block["signature"] = serde_json::Value::String(String::new());
                        }
                        self.native_content.push((index, native_block));
                    }
                    Some("redacted_thinking") => {
                        if block.get("data").and_then(|value| value.as_str()).is_none() {
                            return Err(ProviderAdapterError::new(
                                "Anthropic redacted thinking block is not reconstructable",
                            ));
                        }
                        self.opaque_state_seen = true;
                        self.blocks.push(ContentBlock::HiddenReasoning {
                            index,
                            stopped: false,
                        });
                        self.native_content.push((index, block.clone()));
                    }
                    _ => {
                        self.rejected_unknown = true;
                        self.events
                            .push(rejected_diagnostic(attempt_id, "content_block_start")?);
                        self.blocks.push(ContentBlock::Unsupported {
                            index,
                            stopped: false,
                        });
                    }
                }
            }
            "content_block_delta" => {
                let index = required_index(&value)?;
                let delta = value.get("delta").ok_or_else(|| {
                    ProviderAdapterError::new("Anthropic content block delta is missing")
                })?;
                let block = self
                    .blocks
                    .iter_mut()
                    .find(|block| block.index() == index)
                    .ok_or_else(|| {
                        ProviderAdapterError::new("Anthropic content delta precedes block start")
                    })?;
                if block.stopped() {
                    return Err(ProviderAdapterError::new(
                        "Anthropic content delta follows block stop",
                    ));
                }
                match (block, delta.get("type").and_then(|value| value.as_str())) {
                    (
                        block @ (ContentBlock::Tool { .. } | ContentBlock::RejectedTool { .. }),
                        Some("input_json_delta"),
                    ) => {
                        let Some(fragment) = delta
                            .get("partial_json")
                            .and_then(serde_json::Value::as_str)
                        else {
                            return Err(ProviderAdapterError::new(
                                "Anthropic partial Tool JSON is missing",
                            ));
                        };
                        if let ContentBlock::Tool { id, arguments, .. } = block
                            && !fragment.is_empty()
                        {
                            arguments.push_str(fragment);
                            self.events.push(ProviderEvent::ToolArgumentsDelta {
                                attempt_id: attempt_id.clone(),
                                tool_call_id: id.clone(),
                                fragment: fragment.to_owned(),
                            });
                        }
                    }
                    (ContentBlock::Text { .. }, Some("text_delta")) => {
                        let fragment =
                            required_string(delta.get("text"), "Anthropic text delta is missing")?;
                        self.events.push(ProviderEvent::AssistantTextDelta {
                            attempt_id: attempt_id.clone(),
                            assistant_item_id: self
                                .assistant_item
                                .clone()
                                .expect("text block created its assistant item"),
                            fragment,
                        });
                        append_native_string_field(
                            &mut self.native_content,
                            index,
                            "text",
                            delta
                                .get("text")
                                .and_then(|value| value.as_str())
                                .expect("validated Anthropic text delta"),
                        )?;
                    }
                    (ContentBlock::HiddenReasoning { .. }, Some("thinking_delta")) => {
                        let fragment = required_text(
                            delta.get("thinking"),
                            "Anthropic thinking delta is missing",
                        )?;
                        append_native_string_field(
                            &mut self.native_content,
                            index,
                            "thinking",
                            &fragment,
                        )?;
                    }
                    (ContentBlock::HiddenReasoning { .. }, Some("signature_delta")) => {
                        let fragment = required_text(
                            delta.get("signature"),
                            "Anthropic thinking signature is missing",
                        )?;
                        set_native_string_field(
                            &mut self.native_content,
                            index,
                            "signature",
                            &fragment,
                        )?;
                    }
                    (ContentBlock::Unsupported { .. }, _) => {}
                    _ => {
                        return Err(ProviderAdapterError::new(
                            "Anthropic delta type does not match its content block",
                        ));
                    }
                }
            }
            "content_block_stop" => {
                let index = required_index(&value)?;
                let block = self
                    .blocks
                    .iter_mut()
                    .find(|block| block.index() == index)
                    .ok_or_else(|| {
                        ProviderAdapterError::new(
                            "Anthropic content block stopped before it started",
                        )
                    })?;
                if block.stopped() {
                    return Err(ProviderAdapterError::new(
                        "Anthropic content block stopped more than once",
                    ));
                }
                match block {
                    ContentBlock::Tool { stopped, .. }
                    | ContentBlock::RejectedTool { stopped, .. }
                    | ContentBlock::Text { stopped, .. }
                    | ContentBlock::HiddenReasoning { stopped, .. }
                    | ContentBlock::Unsupported { stopped, .. } => *stopped = true,
                }
            }
            "message_delta" => {
                require_message_started(self.message_id.as_deref())?;
                observe_input_transformations(
                    attempt_id,
                    [
                        value.pointer("/delta/input_transformations"),
                        value.get("input_transformations"),
                    ],
                    &mut self.events,
                    &mut self.observed_transformations,
                )?;
                self.stop_reason = value
                    .pointer("/delta/stop_reason")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                if self.stop_reason.is_some() {
                    self.output_closed = true;
                }
                if self.stop_reason.as_deref() == Some("refusal") {
                    discard_provisional_output(&mut self.events);
                    self.assistant_item = None;
                    self.blocks.clear();
                    self.opaque_state_seen = false;
                }
                let usage = value.get("usage").and_then(serde_json::Value::as_object);
                if let Some(counter) = optional_usage_counter(
                    usage.and_then(|usage| usage.get("input_tokens")),
                    "Anthropic input usage is invalid",
                )? {
                    self.input_tokens = Some(counter);
                }
                if let Some(counter) = optional_usage_counter(
                    usage.and_then(|usage| usage.get("cache_creation_input_tokens")),
                    "Anthropic cache creation usage is invalid",
                )? {
                    self.cache_creation_input_tokens = Some(counter);
                }
                if let Some(counter) = optional_usage_counter(
                    usage.and_then(|usage| usage.get("cache_read_input_tokens")),
                    "Anthropic cache read usage is invalid",
                )? {
                    self.cache_read_input_tokens = Some(counter);
                }
                if let Some(counter) = optional_usage_counter(
                    usage.and_then(|usage| usage.get("output_tokens")),
                    "Anthropic output usage is invalid",
                )? {
                    self.output_tokens = Some(counter);
                }
            }
            "message_stop" => {
                require_message_started(self.message_id.as_deref())?;
                self.message_stop = true;
            }
            "error" => {
                self.output_closed = true;
                discard_provisional_output(&mut self.events);
                self.assistant_item = None;
                self.blocks.clear();
                self.opaque_state_seen = false;
                let code = crate::common::anthropic_error_code(&value["error"]);
                self.explicit_terminal = Some(crate::common::classified_stream_failure(
                    code,
                    value["error"]
                        .get("headers")
                        .or_else(|| value.get("headers")),
                ));
            }
            unknown => {
                self.rejected_unknown = true;
                self.events.push(rejected_diagnostic(attempt_id, unknown)?);
            }
        }
        Ok(())
    }

    fn finish(
        mut self,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        transport_end: NativeTransportEnd,
        malformed_tail: bool,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let clean_terminal_body = transport_end == NativeTransportEnd::CleanEof && !malformed_tail;
        let usage = if self.message_stop && clean_terminal_body {
            anthropic_usage(
                self.input_tokens,
                self.cache_creation_input_tokens,
                self.cache_read_input_tokens,
                self.output_tokens,
            )?
        } else {
            None
        };
        if self.reported.mismatches(target.model().as_str())
            || (self.opaque_state_seen
                && self.snapshot.is_some()
                && target.model().as_str() == self.target_model)
        {
            return Ok(crate::common::model_mismatch_events(
                attempt_id,
                transport_end,
                "anthropic_model_mismatch",
                usage,
            ));
        }
        if let Some(usage) = usage {
            self.events.push(ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage,
            });
        }
        let all_blocks_stopped = self.blocks.iter().all(ContentBlock::stopped);
        let tool_ids = self
            .blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Tool { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let (terminal, confirmed_response) = if self.rejected_unknown {
            discard_provisional_output(&mut self.events);
            (classified_failure("unsupported_lifecycle"), false)
        } else if let Some(terminal) = self.explicit_terminal.take() {
            (terminal, false)
        } else if self.message_stop && all_blocks_stopped && clean_terminal_body {
            match (self.stop_reason.as_deref(), tool_ids.is_empty()) {
                (Some("tool_use"), false) | (Some("end_turn" | "stop_sequence"), true) => {
                    if let Err(error) = self.finalize_proposal(target, attempt_id, tool_ids) {
                        // message_stop confirmed usage even if a later tool invalidates the batch.
                        discard_provisional_output(&mut self.events);
                        self.events.extend(protocol_failure_events_with_detail(
                            attempt_id,
                            transport_end,
                            "anthropic_native_protocol_rejected",
                            error.detail(),
                        ));
                        return Ok(self.events);
                    }
                    (ProviderTerminal::completed(), true)
                }
                (Some(stop @ ("max_tokens" | "model_context_window_exceeded")), _) => {
                    let reason = if stop == "max_tokens" {
                        "Anthropic output limit reached"
                    } else {
                        "Anthropic context window was exceeded"
                    };
                    (
                        ProviderTerminal::incomplete(reason)
                            .map_err(|_| ProviderAdapterError::new("invalid incomplete reason"))?,
                        true,
                    )
                }
                (Some("pause_turn"), _) => {
                    discard_provisional_output(&mut self.events);
                    (classified_failure("unsupported_lifecycle"), true)
                }
                (Some("refusal"), _) => (
                    ProviderTerminal::refused("Anthropic message was refused")
                        .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))?,
                    true,
                ),
                _ => (terminal_for_missing_proof(transport_end), false),
            }
        } else {
            (terminal_for_missing_proof(transport_end), false)
        };
        if terminal.outcome() != codepursuit_core::ModelAttemptOutcome::Completed {
            crate::common::discard_unfinished_tools(&mut self.events);
        }
        let terminal = match (confirmed_response, self.actual_speed) {
            (true, Some(speed)) => terminal.with_speed(speed),
            _ => terminal,
        };
        self.events.push(ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        });
        self.events.push(ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal,
        });
        Ok(self.events)
    }

    fn finalize_proposal(
        &mut self,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        tool_call_ids: Vec<ToolCallId>,
    ) -> Result<(), ProviderAdapterError> {
        validate_native_content(&self.native_content, &self.blocks, self.opaque_state_seen)?;
        if !tool_call_ids.is_empty() {
            finalize_tool_calls(attempt_id, &self.blocks, &mut self.events)?;
        }
        let id = ensure_assistant_item(attempt_id, &mut self.assistant_item, &mut self.events)?;
        if !tool_call_ids.is_empty() || self.snapshot.is_none() || self.opaque_state_seen {
            let continuation =
                encode_native_continuation(attempt_id, &id, &self.native_content, &self.blocks)?;
            self.events.push(assistant_continuation_event(
                target,
                attempt_id,
                &id,
                continuation,
            ));
        }
        self.events.push(ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: id.clone(),
        });
        self.events.push(ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![id],
            tool_call_ids,
        });
        Ok(())
    }
}

struct AnthropicLivePreview {
    attempt_id: ModelAttemptId,
    decoder: NativeSseDecoder,
    state: AnthropicNormalizationState,
    next_chunk: usize,
    failed: bool,
}

impl AnthropicLivePreview {
    fn new(
        adapter: &AnthropicMessagesAdapter,
        attempt_id: &ModelAttemptId,
    ) -> Result<Self, ProviderAdapterError> {
        Ok(Self {
            attempt_id: attempt_id.clone(),
            decoder: NativeSseDecoder::new(),
            state: AnthropicNormalizationState::new(adapter)?,
            next_chunk: 0,
            failed: false,
        })
    }
}

impl NativeProviderLivePreview for AnthropicLivePreview {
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
                if self.state.process_frame(&self.attempt_id, frame).is_err()
                    || (self.state.reported.mismatches(&self.state.target_model)
                        && !self.state.snapshot.is_some_and(|expected| {
                            self.state
                                .reported
                                .model()
                                .is_some_and(|model| model.as_str() == expected)
                        }))
                {
                    self.failed = true;
                    return Some(Vec::new());
                }
            }
            events.append(&mut self.state.events);
        }
        self.next_chunk = chunks.len();
        Some(events)
    }
}

fn finalize_tool_calls(
    attempt_id: &ModelAttemptId,
    blocks: &[ContentBlock],
    events: &mut Vec<ProviderEvent>,
) -> Result<(), ProviderAdapterError> {
    for block in blocks {
        let ContentBlock::Tool { id, arguments, .. } = block else {
            continue;
        };
        let arguments = if arguments.is_empty() {
            "{}".to_owned()
        } else {
            arguments.clone()
        };
        let parsed: serde_json::Value = serde_json::from_str(&arguments).map_err(|_| {
            ProviderAdapterError::new("Anthropic Tool arguments are not valid JSON")
        })?;
        if !parsed.is_object() {
            return Err(ProviderAdapterError::new(
                "Anthropic Tool arguments are not a JSON object",
            ));
        }
        events.push(ProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: id.clone(),
            arguments,
        });
    }
    Ok(())
}

fn validate_native_content(
    native_content: &[(u64, serde_json::Value)],
    blocks: &[ContentBlock],
    opaque_state_seen: bool,
) -> Result<(), ProviderAdapterError> {
    for (_, block) in native_content {
        let object = block.as_object().ok_or_else(|| {
            ProviderAdapterError::new("Anthropic native content block is not an object")
        })?;
        match object.get("type").and_then(|value| value.as_str()) {
            Some("thinking") => {
                if object
                    .get("signature")
                    .and_then(|value| value.as_str())
                    .is_none_or(str::is_empty)
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic thinking block has no terminal signature",
                    ));
                }
            }
            Some("redacted_thinking") => {
                if object
                    .get("data")
                    .and_then(|value| value.as_str())
                    .is_none_or(str::is_empty)
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic redacted thinking block is empty",
                    ));
                }
            }
            Some("tool_use") => {
                let input = object.get("input").ok_or_else(|| {
                    ProviderAdapterError::new("Anthropic Tool block input is missing")
                })?;
                if !input.is_object() {
                    return Err(ProviderAdapterError::new(
                        "Anthropic Tool block input is not an object",
                    ));
                }
            }
            Some("text") => {
                if object
                    .get("text")
                    .and_then(|value| value.as_str())
                    .is_none()
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic text block is not reconstructable",
                    ));
                }
            }
            Some(_) | None => {
                return Err(ProviderAdapterError::new(
                    "Anthropic native content is unsupported",
                ));
            }
        }
    }
    if opaque_state_seen
        && !blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::HiddenReasoning { .. }))
    {
        return Err(ProviderAdapterError::new(
            "Anthropic native thinking state was not retained",
        ));
    }
    Ok(())
}

fn encode_native_continuation(
    attempt_id: &ModelAttemptId,
    assistant_item_id: &AssistantItemId,
    native_content: &[(u64, serde_json::Value)],
    blocks: &[ContentBlock],
) -> Result<codepursuit_core::AssistantContinuation, ProviderAdapterError> {
    let mut content = native_content
        .iter()
        .map(|(_, block)| block.clone())
        .collect::<Vec<_>>();
    let mut bindings = Vec::new();
    for block in blocks {
        let ContentBlock::Tool {
            index,
            id,
            arguments,
            wire_name,
            canonical_name,
            ..
        } = block
        else {
            continue;
        };
        let input = if arguments.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str::<serde_json::Value>(arguments).map_err(|_| {
                ProviderAdapterError::new("Anthropic Tool arguments are not valid JSON")
            })?
        };
        let block_value = content
            .iter_mut()
            .find(|value| {
                value.get("type").and_then(serde_json::Value::as_str) == Some("tool_use")
                    && value.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str())
            })
            .ok_or_else(|| {
                ProviderAdapterError::new("Anthropic native Tool block was not retained")
            })?;
        if block_value.get("name").and_then(serde_json::Value::as_str) != Some(wire_name) {
            return Err(ProviderAdapterError::new(
                "Anthropic native Tool block name was changed",
            ));
        }
        block_value["input"] = input;
        let content_index = native_content
            .iter()
            .position(|(block_index, _)| block_index == index)
            .ok_or_else(|| {
                ProviderAdapterError::new("Anthropic native Tool block was not retained")
            })?;
        bindings.push((
            content_index,
            id.as_str().to_owned(),
            canonical_name.clone(),
        ));
    }
    encode_continuation(attempt_id, assistant_item_id, content, bindings)
}

fn append_native_string_field(
    native_content: &mut [(u64, serde_json::Value)],
    index: u64,
    field: &str,
    fragment: &str,
) -> Result<(), ProviderAdapterError> {
    let value = native_content
        .iter_mut()
        .find(|(block_index, _)| *block_index == index)
        .map(|(_, value)| value)
        .ok_or_else(|| ProviderAdapterError::new("Anthropic native block was not retained"))?;
    let current = value
        .get(field)
        .and_then(|value| value.as_str())
        .ok_or_else(|| ProviderAdapterError::new("Anthropic native block field is invalid"))?;
    value[field] = serde_json::Value::String(format!("{current}{fragment}"));
    Ok(())
}

fn set_native_string_field(
    native_content: &mut [(u64, serde_json::Value)],
    index: u64,
    field: &str,
    value: &str,
) -> Result<(), ProviderAdapterError> {
    let block = native_content
        .iter_mut()
        .find(|(block_index, _)| *block_index == index)
        .map(|(_, value)| value)
        .ok_or_else(|| ProviderAdapterError::new("Anthropic native block was not retained"))?;
    if block
        .get(field)
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        return Err(ProviderAdapterError::new(
            "Anthropic native block field is invalid",
        ));
    }
    block[field] = serde_json::Value::String(value.to_owned());
    Ok(())
}

fn is_direct_tool_caller(block: &serde_json::Value) -> bool {
    match block.get("caller") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Object(caller)) => {
            caller.len() == 1
                && caller.get("type").and_then(|value| value.as_str()) == Some("direct")
        }
        Some(_) => false,
    }
}

fn discard_provisional_output(events: &mut Vec<ProviderEvent>) {
    events.retain(|event| {
        matches!(
            event,
            ProviderEvent::DiagnosticObserved { .. } | ProviderEvent::UsageObserved { .. }
        )
    });
}

impl NativeProviderRequestEncoder for AnthropicMessagesAdapter {
    fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<crate::NativeReasoningEffort>,
        thinking: Option<AnthropicThinking>,
        gemini_thinking: Option<crate::GeminiThinking>,
    ) -> Result<(), ProviderAdapterError> {
        if gemini_thinking.is_some() {
            return Err(ProviderAdapterError::new(
                "Gemini thinking control is not available on this Provider",
            ));
        }
        self.target = self.target.with_model(model);
        self.reasoning_effort = effort;
        self.thinking = thinking;
        Ok(())
    }

    fn encode_request(
        &self,
        request: &ProviderRequest,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<EncodedProviderRequest, ProviderAdapterError> {
        let value = self.request_value(request_context(request)?, max_output_tokens)?;
        encode_json_request(&self.target, &value)
    }
}

impl NativeProviderAdapter for AnthropicMessagesAdapter {
    fn set_anthropic_speed(
        &mut self,
        speed: Option<ProviderSpeed>,
    ) -> Result<(), ProviderAdapterError> {
        if speed
            .as_ref()
            .is_some_and(|speed| !matches!(speed.as_str(), "standard" | "fast"))
        {
            return Err(ProviderAdapterError::new(
                "Anthropic Messages speed must be standard or fast",
            ));
        }
        self.speed = speed;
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
        ProviderContextBudgetConsumer::anthropic(
            self.clone(),
            Some(max_output_tokens.unwrap_or(crate::request::CODING_OUTPUT_TOKENS)),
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
        AnthropicLivePreview::new(self, attempt_id)
            .ok()
            .map(|preview| Box::new(preview) as Box<dyn NativeProviderLivePreview>)
    }

    fn normalize(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        self.normalize_checked(attempt_id, chunks, transport_end)
            .unwrap_or_else(|_| {
                protocol_failure_events(
                    attempt_id,
                    transport_end,
                    "anthropic_native_protocol_rejected",
                )
            })
    }
}

fn required_index(value: &serde_json::Value) -> Result<u64, ProviderAdapterError> {
    value
        .get("index")
        .and_then(|value| value.as_u64())
        .ok_or_else(|| ProviderAdapterError::new("Anthropic content block index is missing"))
}

fn require_message_started(message_id: Option<&str>) -> Result<(), ProviderAdapterError> {
    if message_id.is_none() {
        return Err(ProviderAdapterError::new(
            "Anthropic lifecycle event precedes message_start",
        ));
    }
    Ok(())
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

fn required_text(
    value: Option<&serde_json::Value>,
    detail: &'static str,
) -> Result<String, ProviderAdapterError> {
    value
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or_else(|| ProviderAdapterError::new(detail))
}

fn ensure_assistant_item(
    attempt_id: &ModelAttemptId,
    assistant_item: &mut Option<AssistantItemId>,
    events: &mut Vec<ProviderEvent>,
) -> Result<AssistantItemId, ProviderAdapterError> {
    if let Some(id) = assistant_item {
        return Ok(id.clone());
    }
    let id = AssistantItemId::new(format!("{}-assistant", attempt_id.as_str())).map_err(|_| {
        ProviderAdapterError::new("normalized Anthropic assistant item identity is invalid")
    })?;
    events.push(ProviderEvent::AssistantItemStarted {
        attempt_id: attempt_id.clone(),
        assistant_item_id: id.clone(),
    });
    *assistant_item = Some(id.clone());
    Ok(id)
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
        .map_err(|_| ProviderAdapterError::new("invalid Anthropic diagnostic event type"))?,
    })
}

fn observe_input_transformations(
    attempt_id: &ModelAttemptId,
    locations: [Option<&serde_json::Value>; 2],
    events: &mut Vec<ProviderEvent>,
    observed: &mut HashSet<String>,
) -> Result<(), ProviderAdapterError> {
    for location in locations {
        let Some(value) = location else {
            continue;
        };
        let Some(entries) = value.as_array() else {
            continue;
        };
        for entry in entries {
            if entry.get("type").and_then(serde_json::Value::as_str) != Some("thinking_dropped") {
                continue;
            }
            let Some(kind) = entry.get("reason").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !matches!(kind, "prefix_binding_mismatch" | "model_binding_mismatch") {
                continue;
            }
            let event_type = format!("anthropic.input_transformations.{kind}");
            if observed.insert(event_type.clone()) {
                events.push(ProviderEvent::DiagnosticObserved {
                    attempt_id: attempt_id.clone(),
                    diagnostic: ProviderDiagnostic::new(
                        event_type,
                        ProviderDiagnosticDisposition::Informational,
                    )
                    .map_err(|_| {
                        ProviderAdapterError::new(
                            "invalid Anthropic input transformation diagnostic type",
                        )
                    })?,
                });
            }
        }
    }
    Ok(())
}

fn anthropic_usage(
    input: Option<u64>,
    cache_creation: Option<u64>,
    cache_read: Option<u64>,
    output: Option<u64>,
) -> Result<Option<ProviderUsage>, ProviderAdapterError> {
    if input.is_none() && cache_creation.is_none() && cache_read.is_none() && output.is_none() {
        return Ok(None);
    }
    let input = input
        .unwrap_or(0)
        .checked_add(cache_creation.unwrap_or(0))
        .and_then(|input| input.checked_add(cache_read.unwrap_or(0)))
        .ok_or_else(|| ProviderAdapterError::new("Anthropic input usage counters overflow"))?;
    let total = output
        .map(|output| {
            input
                .checked_add(output)
                .ok_or_else(|| ProviderAdapterError::new("Anthropic usage counters overflow"))
        })
        .transpose()?;
    ProviderUsage::new(
        UsageSource::ProviderReported,
        UsageFinality::Final,
        Some(input),
        output,
        cache_read,
        None,
        total,
    )
    .and_then(|usage| usage.with_cache_creation_input_tokens(cache_creation))
    .map(Some)
    .map_err(|_| ProviderAdapterError::new("Anthropic usage counters are inconsistent"))
}

fn usage_speed(
    value: Option<&serde_json::Value>,
) -> Result<Option<ProviderSpeed>, ProviderAdapterError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(speed)) => ProviderSpeed::new(speed.as_str())
            .map(Some)
            .map_err(|_| ProviderAdapterError::new("Anthropic usage speed is an invalid token")),
        Some(_) => Err(ProviderAdapterError::new(
            "Anthropic usage speed must be a string or null",
        )),
    }
}

fn optional_usage_counter(
    value: Option<&serde_json::Value>,
    detail: &'static str,
) -> Result<Option<u64>, ProviderAdapterError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| ProviderAdapterError::new(detail))
            .map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, ModelAttemptOutcome, ProviderApiSurfaceV1, ProviderEndpointV1,
        ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    };
    use serde_json::{Value, json};

    fn target() -> ProviderTargetV1 {
        ProviderTargetV1::new(
            ProviderKind::new("anthropic").unwrap(),
            ProviderEndpointV1::new("https://anthropic.test", "/", "anthropic-test").unwrap(),
            AccountProfileIdentity::profile("anthropic-profile").unwrap(),
            ProviderApiSurfaceV1::new("messages", "fixture-v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("transport-v1").unwrap(),
        )
    }

    fn speed_start(speed: Option<Value>) -> Value {
        let mut frame = json!({
            "type":"message_start",
            "message":{"id":"speed-message","type":"message","role":"assistant",
                "content":[],"model":"fixture-model","stop_reason":null,"stop_sequence":null,
                "usage":{"input_tokens":20,"output_tokens":0}}
        });
        if let Some(speed) = speed {
            frame["message"]["usage"]["speed"] = speed;
        }
        frame
    }

    fn speed_delta(speed: Option<Value>, stop_reason: Value) -> Value {
        let mut frame = json!({
            "type":"message_delta",
            "delta":{"stop_reason":stop_reason},
            "usage":{"output_tokens":3}
        });
        if let Some(speed) = speed {
            frame["usage"]["speed"] = speed;
        }
        frame
    }

    fn normalize_speed_frames(
        frames: Vec<Value>,
        tail: &str,
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        let mut response = frames
            .into_iter()
            .map(|frame| {
                format!(
                    "event: {}\ndata: {}\n\n",
                    frame["type"].as_str().unwrap(),
                    frame
                )
            })
            .collect::<String>();
        response.push_str(tail);
        AnthropicMessagesAdapter::new(target()).unwrap().normalize(
            &ModelAttemptId::new("speed-attempt").unwrap(),
            &[response.into_bytes()],
            transport_end,
        )
    }

    fn speed_terminal(events: &[ProviderEvent]) -> &ProviderTerminal {
        events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Terminal { terminal, .. } => Some(terminal),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn messages_speed_uses_only_start_and_preserves_usage() {
        for (start, end, expected) in [
            (Some(json!("standard")), None, Some("standard")),
            (
                Some(json!("future-speed_2")),
                Some(json!("fast")),
                Some("future-speed_2"),
            ),
            (
                Some(json!("fast")),
                Some(json!({"unknown":"field"})),
                Some("fast"),
            ),
            (Some(Value::Null), Some(json!("fast")), None),
            (None, None, None),
        ] {
            let frames = vec![
                speed_start(start),
                speed_delta(end, json!("end_turn")),
                json!({"type":"message_stop"}),
            ];
            let events = normalize_speed_frames(frames, "", NativeTransportEnd::CleanEof);
            let terminal = speed_terminal(&events);
            assert_eq!(terminal.outcome(), ModelAttemptOutcome::Completed);
            assert_eq!(terminal.speed().map(ProviderSpeed::as_str), expected);
            let usage = events
                .iter()
                .find_map(|event| match event {
                    ProviderEvent::UsageObserved { usage, .. } => Some(usage),
                    _ => None,
                })
                .unwrap();
            assert_eq!(usage.input_tokens(), Some(20));
            assert_eq!(usage.output_tokens(), Some(3));
            assert_eq!(usage.total_tokens(), Some(23));
        }

        let mut delta = speed_delta(None, json!("end_turn"));
        assert!(delta.as_object_mut().unwrap().remove("usage").is_some());
        let events = normalize_speed_frames(
            vec![
                speed_start(Some(json!("standard"))),
                delta,
                json!({"type":"message_stop"}),
            ],
            "",
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            speed_terminal(&events).speed().map(ProviderSpeed::as_str),
            Some("standard")
        );
    }

    #[test]
    fn messages_speed_invalid_start_values_follow_protocol_failure() {
        let mut invalid_inputs = vec![
            (
                speed_start(Some(json!(42))),
                speed_delta(None, json!("end_turn")),
            ),
            (
                speed_start(Some(json!(""))),
                speed_delta(None, json!("end_turn")),
            ),
            (
                speed_start(Some(json!("not valid"))),
                speed_delta(None, json!("end_turn")),
            ),
            (
                speed_start(Some(json!("x".repeat(65)))),
                speed_delta(None, json!("end_turn")),
            ),
        ];
        let mut no_usage = speed_start(Some(json!("fast")));
        assert!(
            no_usage["message"]
                .as_object_mut()
                .unwrap()
                .remove("usage")
                .is_some()
        );
        invalid_inputs.push((
            no_usage,
            speed_delta(Some(json!("fast")), json!("end_turn")),
        ));

        for (start, delta) in invalid_inputs {
            let events = normalize_speed_frames(
                vec![start, delta, json!({"type":"message_stop"})],
                "",
                NativeTransportEnd::CleanEof,
            );
            let terminal = speed_terminal(&events);
            assert_eq!(terminal.outcome(), ModelAttemptOutcome::Failed);
            assert!(terminal.speed().is_none());
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderEvent::DiagnosticObserved { diagnostic, .. }
                    if diagnostic.event_type() == "anthropic_native_protocol_rejected"
            )));
            assert!(!events.iter().any(|event| matches!(
                event,
                ProviderEvent::AssistantProposalAccepted { .. }
                    | ProviderEvent::UsageObserved { .. }
            )));
        }
    }

    #[test]
    fn messages_speed_requires_existing_terminal_proof() {
        let start = speed_start(Some(json!("standard")));
        let delta = speed_delta(None, json!("end_turn"));
        let stop = json!({"type":"message_stop"});
        let unclosed = json!({"type":"content_block_start","index":0,
            "content_block":{"type":"text","text":""}});
        for (frames, tail, end) in [
            (
                vec![start.clone(), delta.clone()],
                "",
                NativeTransportEnd::CleanEof,
            ),
            (
                vec![start.clone(), delta.clone(), stop.clone()],
                "",
                NativeTransportEnd::LocalAbort,
            ),
            (
                vec![start.clone(), delta.clone(), stop.clone()],
                "event: broken\ndata: {",
                NativeTransportEnd::CleanEof,
            ),
            (
                vec![start.clone(), unclosed, delta.clone(), stop.clone()],
                "",
                NativeTransportEnd::CleanEof,
            ),
            (
                vec![
                    start.clone(),
                    speed_delta(None, json!("future_stop")),
                    stop.clone(),
                ],
                "",
                NativeTransportEnd::CleanEof,
            ),
        ] {
            let events = normalize_speed_frames(frames, tail, end);
            assert_eq!(
                speed_terminal(&events).outcome(),
                ModelAttemptOutcome::OutcomeUnknown
            );
            assert!(speed_terminal(&events).speed().is_none());
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
            );
        }

        let mut wrong_identity = start;
        wrong_identity["message"]["model"] = json!("another-model");
        let events = normalize_speed_frames(
            vec![wrong_identity, delta, stop],
            "",
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            speed_terminal(&events).outcome(),
            ModelAttemptOutcome::Failed
        );
        assert!(speed_terminal(&events).speed().is_none());
    }

    #[test]
    fn messages_speed_is_retained_for_confirmed_incomplete_and_refusal() {
        for (reason, outcome) in [
            ("max_tokens", ModelAttemptOutcome::Incomplete),
            ("refusal", ModelAttemptOutcome::Refused),
        ] {
            let events = normalize_speed_frames(
                vec![
                    speed_start(Some(json!("standard"))),
                    speed_delta(None, json!(reason)),
                    json!({"type":"message_stop"}),
                ],
                "",
                NativeTransportEnd::CleanEof,
            );
            assert_eq!(speed_terminal(&events).outcome(), outcome);
            assert_eq!(
                speed_terminal(&events).speed().map(ProviderSpeed::as_str),
                Some("standard")
            );
        }
    }

    #[test]
    fn truncated_messages_keep_public_text_without_thinking_or_tool_calls() {
        for stop in ["max_tokens", "model_context_window_exceeded"] {
            let events = normalize_speed_frames(
                vec![
                    speed_start(None),
                    json!({"type":"content_block_start","index":0,
                        "content_block":{"type":"thinking","thinking":"private","signature":"signed"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_start","index":1,
                        "content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":1,
                        "delta":{"type":"text_delta","text":"visible"}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"content_block_start","index":2,
                        "content_block":{"type":"tool_use","id":"partial","name":"read_file","input":{}}}),
                    json!({"type":"content_block_delta","index":2,
                        "delta":{"type":"input_json_delta","partial_json":"{"}}),
                    json!({"type":"content_block_stop","index":2}),
                    speed_delta(None, json!(stop)),
                    json!({"type":"message_stop"}),
                ],
                "",
                NativeTransportEnd::CleanEof,
            );
            let [
                ProviderEvent::AssistantItemStarted {
                    assistant_item_id, ..
                },
                ProviderEvent::AssistantTextDelta {
                    assistant_item_id: text_id,
                    fragment,
                    ..
                },
                ProviderEvent::UsageObserved { .. },
                ProviderEvent::TransportEnded { .. },
                ProviderEvent::Terminal { terminal, .. },
            ] = events.as_slice()
            else {
                panic!("unexpected events for {stop}: {events:?}");
            };
            assert_eq!(text_id, assistant_item_id);
            assert_eq!(fragment, "visible");
            assert_eq!(terminal.outcome(), ModelAttemptOutcome::Incomplete);
        }
    }

    #[test]
    fn incremental_preview_emits_each_new_text_frame_once() {
        let adapter = AnthropicMessagesAdapter::new(target()).unwrap();
        let attempt_id = ModelAttemptId::new("anthropic-incremental-preview").unwrap();
        let mut preview = adapter
            .live_preview(&attempt_id)
            .expect("Anthropic should expose an incremental preview");
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg-preview\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"fixture-model\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"one\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"two\"}}\n\n",
        );
        let chunks = body
            .as_bytes()
            .chunks(7)
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let mut accumulated = Vec::new();
        let mut events = Vec::new();
        for chunk in chunks {
            accumulated.push(chunk);
            events.extend(preview.push(&accumulated).unwrap());
        }

        let text = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(text, ["one", "two"]);
    }

    #[test]
    fn incremental_preview_keeps_thinking_private_and_canonical_proof_authoritative() {
        let adapter = AnthropicMessagesAdapter::new(target()).unwrap();
        let attempt_id = ModelAttemptId::new("anthropic-preview-proof").unwrap();
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg-proof\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"fixture-model\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"private-preview-canary\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"private-signature-canary\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let chunks = body
            .as_bytes()
            .chunks(11)
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let mut preview = adapter
            .live_preview(&attempt_id)
            .expect("Anthropic should expose an incremental preview");
        let mut accumulated = Vec::new();
        let mut preview_events = Vec::new();
        for chunk in chunks {
            accumulated.push(chunk);
            preview_events.extend(preview.push(&accumulated).unwrap());
        }
        assert_eq!(
            preview_events
                .iter()
                .filter_map(|event| match event {
                    ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["visible"]
        );
        assert!(!format!("{preview_events:?}").contains("private-preview-canary"));
        assert!(!format!("{preview_events:?}").contains("private-signature-canary"));
        assert!(
            !preview_events
                .iter()
                .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
        );

        let complete = adapter.normalize(
            &attempt_id,
            &[body.as_bytes().to_vec()],
            NativeTransportEnd::CleanEof,
        );
        assert!(
            complete
                .iter()
                .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
        );

        let incomplete_body = body
            .strip_suffix("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
            .expect("fixture has a terminal message_stop")
            .as_bytes()
            .to_vec();
        let incomplete = adapter.normalize(
            &attempt_id,
            &[incomplete_body],
            NativeTransportEnd::CleanEof,
        );
        assert!(
            !incomplete
                .iter()
                .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
        );
    }
}
