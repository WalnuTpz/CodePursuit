use crate::common::{
    NativeProviderAdapter, NativeProviderLivePreview, NativeReasoningEffort, NativeSseDecoder,
    NativeSseFrame, NativeTransportEnd, ProviderAdapterError, ReportedModel,
    assistant_continuation_event, classified_failure, parse_sse_frames,
    protocol_failure_events_with_detail, require_target, terminal_for_missing_proof,
};
use crate::context_budget::ProviderContextBudgetConsumer;
use crate::request::{
    EncodedProviderRequest, ProviderToolDefinition, ProviderToolNameMap,
    encode_chat_completions_request, sealed::NativeProviderRequestEncoder,
};
use codepursuit_core::{
    AssistantContinuation, ProviderEvent, ProviderRequest, ProviderTargetV1, ProviderTerminal,
    ProviderUsage, UsageFinality, UsageSource,
};
use codepursuit_protocol::{AssistantItemId, ModelAttemptId, ToolCallId};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCompletionsDialect {
    DeepSeek,
    ZaiGlm,
    Kimi,
    Custom,
}

impl ChatCompletionsDialect {
    fn provider_kind(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::ZaiGlm => "zai",
            Self::Kimi => "kimi",
            Self::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletionsAdapter {
    target: ProviderTargetV1,
    dialect: ChatCompletionsDialect,
    tools: Vec<ProviderToolDefinition>,
    reasoning_effort: Option<NativeReasoningEffort>,
    include_streaming_usage: bool,
}

impl ChatCompletionsAdapter {
    pub fn new(
        target: ProviderTargetV1,
        dialect: ChatCompletionsDialect,
    ) -> Result<Self, ProviderAdapterError> {
        require_target(&target, dialect.provider_kind(), "chat_completions")?;
        Ok(Self {
            target,
            dialect,
            tools: Vec::new(),
            reasoning_effort: None,
            include_streaming_usage: matches!(
                dialect,
                ChatCompletionsDialect::DeepSeek | ChatCompletionsDialect::Kimi
            ),
        })
    }

    pub fn tools(mut self, tools: Vec<ProviderToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    /// Request a final usage trailer from a service supporting stream_options.
    pub fn include_streaming_usage(mut self, enabled: bool) -> Self {
        self.include_streaming_usage = enabled;
        self
    }

    fn request_parameters(
        &self,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> (
        Option<std::num::NonZeroU32>,
        bool,
        Vec<(&'static str, Value)>,
    ) {
        let extras = match self.dialect {
            ChatCompletionsDialect::DeepSeek
            | ChatCompletionsDialect::ZaiGlm
            | ChatCompletionsDialect::Kimi => self
                .reasoning_effort
                .as_ref()
                .map(|effort| ("reasoning_effort", json!(effort.as_str())))
                .into_iter()
                .collect(),
            ChatCompletionsDialect::Custom => Vec::new(),
        };
        let max_output_tokens = max_output_tokens.or_else(|| {
            (self.dialect == ChatCompletionsDialect::DeepSeek)
                .then_some(crate::request::CODING_OUTPUT_TOKENS)
        });
        (max_output_tokens, self.include_streaming_usage, extras)
    }

    fn normalize_checked(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
        request: Option<&ProviderRequest>,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let (frames, malformed_tail) = parse_sse_frames(chunks, transport_end)?;
        let tool_names = match request {
            Some(request) => ProviderToolNameMap::for_request(&self.tools, request)?,
            None => ProviderToolNameMap::new(&self.tools)?,
        };
        let mut state = ChatNormalizationState::new(self, attempt_id, tool_names)?;
        for frame in frames {
            state.process_frame(attempt_id, frame)?;
        }
        let reported = state.reported.clone();
        let events = state.finish(&self.target, attempt_id, transport_end, malformed_tail)?;
        Ok(reported.attach(&self.target, events))
    }
}

struct ChatNormalizationState {
    target_model: String,
    reported: ReportedModel,
    dialect: ChatCompletionsDialect,
    tool_names: ProviderToolNameMap,
    assistant_item_id: AssistantItemId,
    events: Vec<ProviderEvent>,
    assistant_started: bool,
    tools: BTreeMap<u64, PendingTool>,
    tool_order: Vec<u64>,
    response_id: Option<String>,
    model_seen: bool,
    finish_reason: Option<String>,
    done: bool,
    usage: Option<ProviderUsage>,
    reasoning: Option<String>,
    explicit_failure: Option<ProviderTerminal>,
}

impl ChatNormalizationState {
    fn new(
        adapter: &ChatCompletionsAdapter,
        attempt_id: &ModelAttemptId,
        tool_names: ProviderToolNameMap,
    ) -> Result<Self, ProviderAdapterError> {
        let assistant_item_id = AssistantItemId::new(format!("{}:assistant", attempt_id.as_str()))
            .map_err(|_| ProviderAdapterError::new("derived assistant identity is invalid"))?;
        Ok(Self {
            target_model: adapter.target.model().as_str().to_owned(),
            reported: ReportedModel::default(),
            dialect: adapter.dialect,
            tool_names,
            assistant_item_id,
            events: Vec::new(),
            assistant_started: false,
            tools: BTreeMap::new(),
            tool_order: Vec::new(),
            response_id: None,
            model_seen: false,
            finish_reason: None,
            done: false,
            usage: None,
            reasoning: None,
            explicit_failure: None,
        })
    }

    fn process_frame(
        &mut self,
        attempt_id: &ModelAttemptId,
        frame: NativeSseFrame,
    ) -> Result<(), ProviderAdapterError> {
        let value = frame.value;
        if value.as_str() == Some("[DONE]") {
            if self.done {
                return Err(ProviderAdapterError::new(
                    "Chat Completions DONE marker is duplicated",
                ));
            }
            self.done = true;
            return Ok(());
        }
        if self.done {
            return Err(ProviderAdapterError::new(
                "Chat Completions frame follows DONE",
            ));
        }
        if self.finish_reason.is_some() && value.get("error").is_some() {
            return Err(ProviderAdapterError::new(
                "Chat Completions failure follows a finish reason",
            ));
        }
        if self.explicit_failure.is_some() {
            return Err(ProviderAdapterError::new(
                "Chat Completions frame follows an explicit failure",
            ));
        }
        if let Some(error) = value.get("error") {
            let code = if self.dialect == ChatCompletionsDialect::Custom {
                crate::common::openai_error_code(error)
            } else {
                error
                    .get("code")
                    .and_then(Value::as_str)
                    .or_else(|| error.get("type").and_then(Value::as_str))
                    .unwrap_or("provider_error")
            };
            self.explicit_failure = Some(crate::common::classified_stream_failure(
                code,
                error.get("headers").or_else(|| value.get("headers")),
            ));
            return Ok(());
        }
        if let Some(observed) = value.get("id") {
            let id = observed
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    ProviderAdapterError::new("Chat Completions response identity is invalid")
                })?;
            if self
                .response_id
                .as_deref()
                .is_some_and(|expected| expected != id)
            {
                return Err(ProviderAdapterError::new(
                    "Chat Completions response identity changed",
                ));
            }
            self.response_id.get_or_insert_with(|| id.to_owned());
        }
        if let Some(observed) = value.get("model") {
            let model = observed
                .as_str()
                .filter(|model| !model.is_empty())
                .ok_or_else(|| {
                    ProviderAdapterError::new("Chat Completions model identity is invalid")
                })?;
            self.reported.observe(Some(model));
            self.model_seen = true;
        }
        if let Some(observed) = value.get("usage")
            && !observed.is_null()
        {
            self.usage = Some(parse_usage(observed)?);
        }
        let choices = value
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderAdapterError::new("Chat Completions choices are missing"))?;
        if self.finish_reason.is_some() && !choices.is_empty() {
            return Err(ProviderAdapterError::new(
                "Chat Completions output follows a finish reason",
            ));
        }
        if choices.is_empty() {
            return Ok(());
        }
        let [choice] = choices.as_slice() else {
            return Err(ProviderAdapterError::new(
                "Chat Completions requires exactly one choice",
            ));
        };
        if choice.get("index").and_then(Value::as_u64) != Some(0) {
            return Err(ProviderAdapterError::new(
                "Chat Completions choice index is invalid",
            ));
        }
        let delta = choice
            .get("delta")
            .and_then(Value::as_object)
            .ok_or_else(|| ProviderAdapterError::new("Chat Completions delta is missing"))?;
        if delta
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| role != "assistant")
        {
            return Err(ProviderAdapterError::new(
                "Chat Completions delta role is not assistant",
            ));
        }
        if let Some(content) = delta.get("content").and_then(Value::as_str)
            && !content.is_empty()
        {
            if !self.assistant_started {
                self.events.push(ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: self.assistant_item_id.clone(),
                });
                self.assistant_started = true;
            }
            self.events.push(ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: self.assistant_item_id.clone(),
                fragment: content.to_owned(),
            });
        }
        if self.dialect == ChatCompletionsDialect::Custom
            && let Some(value) = delta.get("reasoning_content")
            && !value.is_null()
        {
            let fragment = value.as_str().ok_or_else(|| {
                ProviderAdapterError::new(
                    "Custom Chat Completions reasoning_content is not supported text",
                )
            })?;
            if !fragment.is_empty() {
                return Err(ProviderAdapterError::new(
                    "Custom Chat Completions reasoning_content is unsupported",
                ));
            }
        }
        let reasoning_field = match self.dialect {
            ChatCompletionsDialect::Custom => "reasoning",
            ChatCompletionsDialect::DeepSeek
            | ChatCompletionsDialect::ZaiGlm
            | ChatCompletionsDialect::Kimi => "reasoning_content",
        };
        if let Some(value) = delta.get(reasoning_field)
            && !value.is_null()
        {
            let fragment = value.as_str().ok_or_else(|| match self.dialect {
                ChatCompletionsDialect::Custom => {
                    ProviderAdapterError::new("Chat Completions reasoning is not text")
                }
                ChatCompletionsDialect::DeepSeek
                | ChatCompletionsDialect::ZaiGlm
                | ChatCompletionsDialect::Kimi => {
                    ProviderAdapterError::new("Chat Completions reasoning content is not text")
                }
            })?;
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(fragment);
        }
        if let Some(tool_deltas) = delta.get("tool_calls") {
            let tool_deltas = tool_deltas.as_array().ok_or_else(|| {
                ProviderAdapterError::new("Chat Completions Tool deltas are invalid")
            })?;
            for tool_delta in tool_deltas {
                let index = tool_delta
                    .get("index")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        ProviderAdapterError::new("Chat Completions Tool index is missing")
                    })?;
                let observed_id = match tool_delta.get("id") {
                    Some(value) => Some(
                        ToolCallId::new(value.as_str().ok_or_else(|| {
                            ProviderAdapterError::new("Chat Completions Tool ID is invalid")
                        })?)
                        .map_err(|_| {
                            ProviderAdapterError::new("Chat Completions Tool ID is invalid")
                        })?,
                    ),
                    None => None,
                };
                if observed_id.as_ref().is_some_and(|id| {
                    self.tools.iter().any(|(other_index, pending)| {
                        *other_index != index && pending.id.as_ref() == Some(id)
                    })
                }) {
                    return Err(ProviderAdapterError::new(
                        "Chat Completions Tool ID is duplicated",
                    ));
                }
                if !self.tools.contains_key(&index) {
                    self.tool_order.push(index);
                }
                let pending = self.tools.entry(index).or_default();
                if let Some(kind) = tool_delta.get("type") {
                    if kind.as_str() != Some("function") {
                        return Err(ProviderAdapterError::new(
                            "Chat Completions Tool type is unsupported",
                        ));
                    }
                    pending.function_type_seen = true;
                }
                if let Some(id) = observed_id {
                    if pending.id.as_ref().is_some_and(|expected| expected != &id) {
                        return Err(ProviderAdapterError::new(
                            "Chat Completions Tool ID changed",
                        ));
                    }
                    pending.id.get_or_insert(id);
                }
                let function = tool_delta.get("function").and_then(Value::as_object);
                if let Some(wire_name) = function
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                {
                    if wire_name.trim().is_empty() {
                        return Err(ProviderAdapterError::new(
                            "Chat Completions Tool name is invalid",
                        ));
                    }
                    let name = self.tool_names.canonical_name(wire_name);
                    if pending
                        .name
                        .as_deref()
                        .is_some_and(|expected| expected != name)
                    {
                        return Err(ProviderAdapterError::new(
                            "Chat Completions Tool name changed",
                        ));
                    }
                    pending.name.get_or_insert_with(|| name.to_owned());
                }
                if !pending.started
                    && let (Some(id), Some(name)) = (&pending.id, &pending.name)
                {
                    self.events.push(ProviderEvent::ToolCallStarted {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: id.clone(),
                        name: name.clone(),
                    });
                    pending.started = true;
                }
                if let Some(arguments) = function
                    .and_then(|function| function.get("arguments"))
                    .and_then(Value::as_str)
                    && !arguments.is_empty()
                {
                    if !pending.started {
                        return Err(ProviderAdapterError::new(
                            "Chat Completions Tool arguments precede identity",
                        ));
                    }
                    pending.arguments.push_str(arguments);
                    self.events.push(ProviderEvent::ToolArgumentsDelta {
                        attempt_id: attempt_id.clone(),
                        tool_call_id: pending.id.clone().expect("started Tool has an ID"),
                        fragment: arguments.to_owned(),
                    });
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
            && self.finish_reason.replace(reason.to_owned()).is_some()
        {
            return Err(ProviderAdapterError::new(
                "Chat Completions finish reason is duplicated",
            ));
        }
        Ok(())
    }

    fn push_provisional_usage(&mut self, attempt_id: &ModelAttemptId) {
        if let Some(usage) = self.usage.take() {
            let usage = ProviderUsage::new(
                usage.source(),
                UsageFinality::Provisional,
                usage.input_tokens(),
                usage.output_tokens(),
                usage.cached_input_tokens(),
                usage.reasoning_tokens(),
                usage.total_tokens(),
            )
            .expect("validated Chat usage can be marked provisional");
            self.events.push(ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage,
            });
        }
    }

    fn finish(
        mut self,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        transport_end: NativeTransportEnd,
        malformed_tail: bool,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        if self.explicit_failure.is_some()
            || transport_end != NativeTransportEnd::CleanEof
            || malformed_tail
            || !self.done
        {
            if self.reported.mismatches(&self.target_model) {
                self.events.clear();
                self.push_provisional_usage(attempt_id);
                self.events.extend(protocol_failure_events_with_detail(
                    attempt_id,
                    transport_end,
                    "chat_completions.protocol_failure",
                    "Chat Completions model does not match the target",
                ));
                return Ok(self.events);
            }
            crate::common::discard_unfinished_tools(&mut self.events);
            self.push_provisional_usage(attempt_id);
            self.events.push(ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            });
            self.events.push(ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: self
                    .explicit_failure
                    .unwrap_or_else(|| terminal_for_missing_proof(transport_end)),
            });
            return Ok(self.events);
        }
        if self.response_id.is_none() || !self.model_seen {
            return Err(ProviderAdapterError::new(
                "Chat Completions completed without stable response identity",
            ));
        }
        let finish_reason = self.finish_reason.as_deref().ok_or_else(|| {
            ProviderAdapterError::new("Chat Completions finish reason is missing")
        })?;
        if (matches!(finish_reason, "stop") && !self.tools.is_empty())
            || (matches!(finish_reason, "tool_calls") && self.tools.is_empty())
        {
            return Err(ProviderAdapterError::new(
                "Chat Completions finish reason contradicts its Tool output",
            ));
        }
        let terminal = finish_terminal(finish_reason, self.dialect)?;
        if self.reported.mismatches(&self.target_model) {
            return Ok(crate::common::model_mismatch_events(
                attempt_id,
                transport_end,
                "chat_model_mismatch",
                self.usage,
            ));
        }
        // The stream has proved its final usage even if local validation
        // rejects the proposal. Drop all output together on that failure.
        let usage = self.usage.take().map(|usage| ProviderEvent::UsageObserved {
            attempt_id: attempt_id.clone(),
            usage,
        });
        let mut events = match self.finalize_output(target, attempt_id, &terminal) {
            Ok(events) => events,
            Err(error) => {
                let mut events = protocol_failure_events_with_detail(
                    attempt_id,
                    transport_end,
                    "chat_completions.protocol_failure",
                    error.detail(),
                );
                if let Some(usage) = usage {
                    events.insert(0, usage);
                }
                return Ok(events);
            }
        };
        events.extend(usage);
        events.push(ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        });
        events.push(ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal,
        });
        Ok(events)
    }

    fn finalize_output(
        mut self,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        terminal: &ProviderTerminal,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let success = terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed;
        let mut tool_ids = Vec::new();
        if success {
            if !self.assistant_started && self.tools.is_empty() {
                return Err(ProviderAdapterError::new(
                    "Chat Completions completed without visible output or Tools",
                ));
            }
            if let Some(reasoning) = self.reasoning {
                if !self.assistant_started {
                    self.events.push(ProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: self.assistant_item_id.clone(),
                    });
                    self.assistant_started = true;
                }
                self.events.push(assistant_continuation_event(
                    target,
                    attempt_id,
                    &self.assistant_item_id,
                    AssistantContinuation::new(reasoning),
                ));
            }
            for index in self.tool_order {
                let pending = self
                    .tools
                    .get(&index)
                    .expect("first-seen Tool index remains in the pending map");
                if !pending.function_type_seen {
                    return Err(ProviderAdapterError::new(
                        "Chat Completions Tool type is missing",
                    ));
                }
                let id = pending.id.clone().ok_or_else(|| {
                    ProviderAdapterError::new("Chat Completions Tool ID is missing")
                })?;
                if !pending.started {
                    return Err(ProviderAdapterError::new(
                        "Chat Completions Tool never started",
                    ));
                }
                let arguments: Value = serde_json::from_str(&pending.arguments).map_err(|_| {
                    ProviderAdapterError::new("Chat Completions Tool arguments are invalid JSON")
                })?;
                if !arguments.is_object() {
                    return Err(ProviderAdapterError::new(
                        "Chat Completions Tool arguments are not an object",
                    ));
                }
                self.events.push(ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: id.clone(),
                    arguments: pending.arguments.clone(),
                });
                tool_ids.push(id);
            }
            if self.assistant_started {
                self.events.push(ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: self.assistant_item_id.clone(),
                });
            }
            let assistant_item_ids = self
                .assistant_started
                .then_some(self.assistant_item_id)
                .into_iter()
                .collect::<Vec<_>>();
            self.events.push(ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids,
                tool_call_ids: tool_ids,
            });
        } else {
            crate::common::discard_unfinished_tools(&mut self.events);
        }
        Ok(self.events)
    }
}

struct ChatCompletionsLivePreview {
    attempt_id: ModelAttemptId,
    decoder: NativeSseDecoder,
    state: ChatNormalizationState,
    next_chunk: usize,
    failed: bool,
    #[cfg(test)]
    processed_frames: usize,
}

impl ChatCompletionsLivePreview {
    fn new(
        adapter: &ChatCompletionsAdapter,
        attempt_id: &ModelAttemptId,
        request: Option<&ProviderRequest>,
    ) -> Result<Self, ProviderAdapterError> {
        let tool_names = match request {
            Some(request) => ProviderToolNameMap::for_request(&adapter.tools, request)?,
            None => ProviderToolNameMap::new(&adapter.tools)?,
        };
        Ok(Self {
            attempt_id: attempt_id.clone(),
            decoder: NativeSseDecoder::new(),
            state: ChatNormalizationState::new(adapter, attempt_id, tool_names)?,
            next_chunk: 0,
            failed: false,
            #[cfg(test)]
            processed_frames: 0,
        })
    }
}

impl NativeProviderLivePreview for ChatCompletionsLivePreview {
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
                #[cfg(test)]
                {
                    self.processed_frames += 1;
                }
                if self.state.process_frame(&self.attempt_id, frame).is_err()
                    || self.state.reported.mismatches(&self.state.target_model)
                {
                    self.failed = true;
                    return Some(Vec::new());
                }
            }
            // The state retains protocol facts, while emitted deltas are
            // drained after each transport callback. The final canonical pass
            // still constructs its own event list from the same state logic.
            events.append(&mut self.state.events);
        }
        self.next_chunk = chunks.len();
        Some(events)
    }
}

impl NativeProviderRequestEncoder for ChatCompletionsAdapter {
    fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<NativeReasoningEffort>,
        anthropic_thinking: Option<crate::AnthropicThinking>,
        gemini_thinking: Option<crate::GeminiThinking>,
    ) -> Result<(), ProviderAdapterError> {
        let target = self.target.with_model(model);
        if gemini_thinking.is_some() {
            return Err(ProviderAdapterError::new(
                "Gemini thinking control is not available on this Provider",
            ));
        }
        if anthropic_thinking.is_some() {
            return Err(ProviderAdapterError::new(
                "Anthropic thinking control is not available on this Provider",
            ));
        }
        if effort.is_some() && self.dialect == ChatCompletionsDialect::Custom {
            return Err(ProviderAdapterError::new(
                "Native reasoning-effort control is not connected in CodePursuit for this Provider",
            ));
        }
        self.target = target;
        self.reasoning_effort = effort;
        Ok(())
    }

    fn encode_request(
        &self,
        request: &ProviderRequest,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<EncodedProviderRequest, ProviderAdapterError> {
        let (max_output_tokens, include_usage, extras) = self.request_parameters(max_output_tokens);
        encode_chat_completions_request(
            &self.target,
            &self.tools,
            request,
            max_output_tokens,
            include_usage,
            extras,
        )
    }
}

impl NativeProviderAdapter for ChatCompletionsAdapter {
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
        let (max_output_tokens, include_usage, extras) = self.request_parameters(max_output_tokens);
        ProviderContextBudgetConsumer::chat(
            self.target.clone(),
            self.tools.clone(),
            include_usage,
            extras,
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
        ChatCompletionsLivePreview::new(self, attempt_id, None)
            .ok()
            .map(|preview| Box::new(preview) as Box<dyn NativeProviderLivePreview>)
    }

    fn live_preview_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
    ) -> Option<Box<dyn NativeProviderLivePreview>> {
        ChatCompletionsLivePreview::new(self, attempt_id, Some(request))
            .ok()
            .map(|preview| Box::new(preview) as Box<dyn NativeProviderLivePreview>)
    }

    fn normalize(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        self.normalize_checked(attempt_id, chunks, transport_end, None)
            .unwrap_or_else(|error| {
                protocol_failure_events_with_detail(
                    attempt_id,
                    transport_end,
                    "chat_completions.protocol_failure",
                    error.detail(),
                )
            })
    }

    fn normalize_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        self.normalize_checked(attempt_id, chunks, transport_end, Some(request))
            .unwrap_or_else(|error| {
                protocol_failure_events_with_detail(
                    attempt_id,
                    transport_end,
                    "chat_completions.protocol_failure",
                    error.detail(),
                )
            })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PendingTool {
    id: Option<ToolCallId>,
    name: Option<String>,
    arguments: String,
    started: bool,
    function_type_seen: bool,
}

fn parse_usage(value: &Value) -> Result<ProviderUsage, ProviderAdapterError> {
    let details = value
        .get("completion_tokens_details")
        .and_then(Value::as_object);
    let prompt_details = value
        .get("prompt_tokens_details")
        .and_then(Value::as_object);
    ProviderUsage::new(
        UsageSource::ProviderReported,
        UsageFinality::Final,
        value.get("prompt_tokens").and_then(Value::as_u64),
        value.get("completion_tokens").and_then(Value::as_u64),
        prompt_details
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_u64)),
        details
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64),
        value.get("total_tokens").and_then(Value::as_u64),
    )
    .map_err(|_| ProviderAdapterError::new("Chat Completions usage is invalid"))
}

fn finish_terminal(
    reason: &str,
    dialect: ChatCompletionsDialect,
) -> Result<ProviderTerminal, ProviderAdapterError> {
    match reason {
        "stop" | "tool_calls" => Ok(ProviderTerminal::completed()),
        "length" => ProviderTerminal::incomplete("Provider output limit reached")
            .map_err(|_| ProviderAdapterError::new("invalid incomplete reason")),
        "content_filter" | "sensitive" => {
            ProviderTerminal::refused("Provider content policy blocked the response")
                .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))
        }
        "network_error" if dialect == ChatCompletionsDialect::ZaiGlm => {
            Ok(classified_failure("network_error"))
        }
        "model_context_window_exceeded" if dialect == ChatCompletionsDialect::ZaiGlm => {
            ProviderTerminal::incomplete("Provider context window was exceeded")
                .map_err(|_| ProviderAdapterError::new("invalid incomplete reason"))
        }
        "insufficient_system_resource" if dialect == ChatCompletionsDialect::DeepSeek => {
            Ok(classified_failure("overloaded"))
        }
        _ => Err(ProviderAdapterError::new(
            "Chat Completions finish reason is unsupported",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    };

    fn target() -> ProviderTargetV1 {
        ProviderTargetV1::new(
            ProviderKind::new("deepseek").unwrap(),
            ProviderEndpointV1::new("https://deepseek.test", "/", "deepseek-test").unwrap(),
            AccountProfileIdentity::profile("deepseek-profile").unwrap(),
            ProviderApiSurfaceV1::new("chat_completions", "fixture-v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("transport-v1").unwrap(),
        )
    }

    #[test]
    fn live_preview_consumes_each_new_sse_frame_once() {
        let adapter =
            ChatCompletionsAdapter::new(target(), ChatCompletionsDialect::DeepSeek).unwrap();
        let attempt_id = ModelAttemptId::new("incremental-preview").unwrap();
        let mut preview = ChatCompletionsLivePreview::new(&adapter, &attempt_id, None).unwrap();
        let chunks = (0..64)
            .flat_map(|index| {
                let frame = format!(
                    "data: {{\"id\":\"response\",\"model\":\"fixture-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{index} \"}},\"finish_reason\":null}}]}}\n\n"
                )
                .into_bytes();
                let midpoint = frame.len() / 2;
                vec![frame[..midpoint].to_vec(), frame[midpoint..].to_vec()]
            })
            .collect::<Vec<_>>();
        let mut accumulated = Vec::new();
        let mut events = Vec::new();

        for chunk in &chunks {
            accumulated.push(chunk.clone());
            events.extend(preview.push(&accumulated).unwrap());
        }

        assert_eq!(preview.processed_frames, 64);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                    _ => None,
                })
                .count(),
            64
        );
    }

    #[test]
    fn rejected_tool_keeps_final_usage_and_reported_model_after_done() {
        let adapter =
            ChatCompletionsAdapter::new(target(), ChatCompletionsDialect::DeepSeek).unwrap();
        let attempt_id = ModelAttemptId::new("invalid-tool-arguments").unwrap();
        for (reported, diagnostic_type, message) in [
            (
                "fixture-model",
                "chat_completions.protocol_failure",
                "Chat Completions Tool arguments are not an object",
            ),
            (
                "other-model",
                "chat_model_mismatch",
                "The reported model does not match the requested model",
            ),
        ] {
            let response = json!({
                "id": "response", "model": reported,
                "choices": [{"index": 0, "finish_reason": "tool_calls", "delta": {
                    "reasoning_content": "private",
                    "tool_calls": [
                        {"index": 0, "id": "first", "type": "function",
                         "function": {"name": "read_file", "arguments": "{}"}},
                        {"index": 1, "id": "second", "type": "function",
                         "function": {"name": "read_file", "arguments": "[]"}}
                    ]
                }}]
            });
            let trailer = json!({
                "id": "response", "model": reported, "choices": [],
                "usage": {
                    "prompt_tokens": 7, "completion_tokens": 4, "total_tokens": 11,
                    "prompt_cache_hit_tokens": 3, "completion_tokens_details": {"reasoning_tokens": 2}
                }
            });
            let chunks =
                [format!("data: {response}\n\ndata: {trailer}\n\ndata: [DONE]\n\n").into_bytes()];
            let events = adapter.normalize(&attempt_id, &chunks, NativeTransportEnd::CleanEof);

            let [
                ProviderEvent::UsageObserved { usage, .. },
                ProviderEvent::DiagnosticObserved { diagnostic, .. },
                ProviderEvent::TransportEnded { .. },
                ProviderEvent::Terminal { terminal, .. },
            ] = events.as_slice()
            else {
                panic!("expected only usage and protocol failure, got {events:?}");
            };
            assert_eq!(usage.source(), UsageSource::ProviderReported);
            assert_eq!(usage.finality(), UsageFinality::Final);
            assert_eq!(usage.input_tokens(), Some(7));
            assert_eq!(usage.output_tokens(), Some(4));
            assert_eq!(usage.cached_input_tokens(), Some(3));
            assert_eq!(usage.reasoning_tokens(), Some(2));
            assert_eq!(usage.total_tokens(), Some(11));
            assert_eq!(diagnostic.event_type(), diagnostic_type);
            let models = terminal.models().unwrap();
            assert_eq!(models.requested(), adapter.target.model());
            assert_eq!(models.reported().unwrap().as_str(), reported);
            assert_eq!(
                terminal.outcome(),
                codepursuit_core::ModelAttemptOutcome::Failed
            );
            let Some(codepursuit_core::ProviderTerminalCause::Failure(error)) = terminal.cause()
            else {
                panic!("expected a classified failure");
            };
            assert_eq!(
                error.class(),
                codepursuit_core::ProviderFailureClass::UnsupportedCapability
            );
            assert_eq!(error.message(), message);
        }
    }

    #[test]
    fn rejected_model_identity_retains_static_failure_detail_without_wire_value() {
        let adapter =
            ChatCompletionsAdapter::new(target(), ChatCompletionsDialect::DeepSeek).unwrap();
        let attempt_id = ModelAttemptId::new("identity-mismatch").unwrap();
        let sentinel = "UNTRUSTED_MODEL_SENTINEL";
        let chunks = vec![
            format!(
                "data: {{\"id\":\"response\",\"model\":\"{sentinel}\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":null}}]}}\n\n"
            )
            .into_bytes(),
        ];

        let events = adapter.normalize(&attempt_id, &chunks, NativeTransportEnd::CleanEof);

        assert_eq!(events.len(), 3);
        match &events[0] {
            ProviderEvent::DiagnosticObserved { diagnostic, .. } => {
                assert_eq!(diagnostic.event_type(), "chat_completions.protocol_failure");
                assert_eq!(
                    diagnostic.disposition(),
                    codepursuit_core::ProviderDiagnosticDisposition::RejectedUnsafe
                );
            }
            event => panic!("expected protocol diagnostic, got {event:?}"),
        }
        assert!(matches!(events[1], ProviderEvent::TransportEnded { .. }));
        match &events[2] {
            ProviderEvent::Terminal { terminal, .. } => {
                assert_eq!(
                    terminal.outcome(),
                    codepursuit_core::ModelAttemptOutcome::Failed
                );
                match terminal.cause() {
                    Some(codepursuit_core::ProviderTerminalCause::Failure(error)) => {
                        assert_eq!(
                            error.class(),
                            codepursuit_core::ProviderFailureClass::UnsupportedCapability
                        );
                        assert_eq!(error.code(), "unsupported_capability");
                        assert_eq!(
                            error.message(),
                            "Chat Completions model does not match the target"
                        );
                    }
                    cause => panic!("expected classified failure, got {cause:?}"),
                }
            }
            event => panic!("expected terminal, got {event:?}"),
        }
        assert!(!format!("{events:?}").contains(sentinel));

        let events = adapter.normalize(&attempt_id, &chunks, NativeTransportEnd::IoError);
        match events.last() {
            Some(ProviderEvent::Terminal { terminal, .. }) => {
                assert_eq!(
                    terminal.outcome(),
                    codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
                );
                assert!(matches!(
                    terminal.cause(),
                    Some(codepursuit_core::ProviderTerminalCause::AbnormalEof)
                ));
            }
            event => panic!("expected terminal, got {event:?}"),
        }
        assert!(!format!("{events:?}").contains(sentinel));
    }
}
