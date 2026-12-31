use crate::common::{
    NativeProviderAdapter, NativeProviderLivePreview, NativeSseDecoder, NativeSseFrame,
    NativeTransportEnd, ProviderAdapterError, ReportedModel, assistant_continuation_event,
    classified_failure, model_mismatch_events, parse_sse_frames_with_prefix,
    protocol_failure_events, require_target, terminal_for_missing_proof,
};
use crate::context_budget::ProviderContextBudgetConsumer;
use crate::gemini_parts::{
    ContinuationBinding, GeminiCheckpoint, GeminiOriginalInput, encode_continuation,
};
use crate::request::{
    EncodedProviderRequest, ProviderToolDefinition, ProviderToolNameMap, encode_gemini_request,
    sealed::NativeProviderRequestEncoder,
};
use codepursuit_core::{
    InvalidToolProposal, ProviderContinuationCheckpoint, ProviderContinuationInput,
    ProviderContinuationOffer, ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderEvent,
    ProviderRequest, ProviderTargetV1, ProviderTerminal, ProviderUsage, ToolProposal,
    UsageFinality, UsageSource,
};
use codepursuit_protocol::{AssistantItemId, ModelAttemptId, ToolCallId};
use std::collections::HashSet;

/// Gemini GenerateContent's native thinking control.
///
/// The token or budget is deliberately kept exact. Model-specific support and
/// semantics remain a service concern; the adapter only validates the shape
/// needed to encode the selected control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiThinking(GeminiThinkingKind);

#[derive(Debug, Clone, PartialEq, Eq)]
enum GeminiThinkingKind {
    Level(String),
    Budget(i32),
}

impl GeminiThinking {
    pub fn level(value: impl Into<String>) -> Result<Self, ProviderAdapterError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(ProviderAdapterError::new(
                "Gemini thinking level must be a non-empty ASCII token of at most 64 bytes",
            ));
        }
        Ok(Self(GeminiThinkingKind::Level(value)))
    }

    pub fn budget(budget_tokens: i32) -> Result<Self, ProviderAdapterError> {
        if budget_tokens < -1 {
            return Err(ProviderAdapterError::new(
                "Gemini thinking budget must be at least -1",
            ));
        }
        Ok(Self(GeminiThinkingKind::Budget(budget_tokens)))
    }

    pub fn level_value(&self) -> Option<&str> {
        match &self.0 {
            GeminiThinkingKind::Level(value) => Some(value),
            GeminiThinkingKind::Budget(_) => None,
        }
    }

    pub fn budget_tokens(&self) -> Option<i32> {
        match &self.0 {
            GeminiThinkingKind::Level(_) => None,
            GeminiThinkingKind::Budget(value) => Some(*value),
        }
    }
}

const GEMINI_PART_DATA_FIELDS: [&str; 9] = [
    "text",
    "inlineData",
    "functionCall",
    "functionResponse",
    "fileData",
    "executableCode",
    "codeExecutionResult",
    "toolCall",
    "toolResponse",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiGenerateContentAdapter {
    target: ProviderTargetV1,
    tools: Vec<ProviderToolDefinition>,
    thinking: Option<GeminiThinking>,
}

impl GeminiGenerateContentAdapter {
    pub fn new(target: ProviderTargetV1) -> Result<Self, ProviderAdapterError> {
        require_target(&target, "gemini", "generate_content")?;
        Ok(Self {
            target,
            tools: Vec::new(),
            thinking: None,
        })
    }

    pub fn tools(mut self, tools: Vec<ProviderToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    fn normalize_checked(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
        dispatch: Option<(&ProviderRequest, &EncodedProviderRequest, &ProviderTargetV1)>,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let (frames, malformed_tail, parse_error) =
            parse_sse_frames_with_prefix(chunks, transport_end)?;
        if let [frame] = frames.as_slice()
            && transport_end == NativeTransportEnd::CleanEof
            && !malformed_tail
            && parse_error.is_none()
            && frame
                .value
                .as_object()
                .is_some_and(|object| object.len() == 1)
            && crate::common::gemini_input_overflow(&frame.value["error"])
        {
            validate_gemini_frame(frame)?;
            return Ok(vec![
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: classified_failure("context_length_exceeded"),
                },
            ]);
        }
        let mut state = match dispatch.and_then(|(_, encoded, _)| encoded.gemini_tool_names()) {
            Some(tool_names) => {
                GeminiNormalizationState::with_tool_names(tool_names.clone(), false)
            }
            None => GeminiNormalizationState::new(&self.tools)?,
        };
        let mut reported = ReportedModel::default();
        for frame in frames {
            let model = frame
                .value
                .get("modelVersion")
                .map(|model| model.as_str().map(str::to_owned));
            if matches!(
                state.finish_reason.as_deref(),
                Some("CONTINUATION" | "MAX_TOKENS")
            ) {
                let previous_usage = state.usage_value.take();
                if state.process_frame(attempt_id, frame).is_err() {
                    state.usage_value = previous_usage;
                    return state.finish(
                        &self.target,
                        attempt_id,
                        transport_end,
                        true,
                        dispatch,
                        reported,
                    );
                }
                if state.usage_value.is_none() {
                    state.usage_value = previous_usage;
                }
            } else {
                state.process_frame(attempt_id, frame)?;
            }
            if let Some(model) = model
                && !reported.model().is_some_and(|previous| {
                    model.as_deref().map(gemini_model_id)
                        == Some(gemini_model_id(previous.as_str()))
                })
            {
                reported.observe(model.as_deref());
            }
        }
        if let Some(error) = parse_error {
            if matches!(
                state.finish_reason.as_deref(),
                Some("CONTINUATION" | "MAX_TOKENS")
            ) && !state.rejected_unknown
                && state.explicit_terminal.is_none()
            {
                return state.finish(
                    &self.target,
                    attempt_id,
                    transport_end,
                    true,
                    dispatch,
                    reported,
                );
            }
            return Err(error);
        }
        state.finish(
            &self.target,
            attempt_id,
            transport_end,
            malformed_tail,
            dispatch,
            reported,
        )
    }
}

fn gemini_model_id(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

fn validate_gemini_frame(frame: &NativeSseFrame) -> Result<(), ProviderAdapterError> {
    if frame
        .event
        .as_deref()
        .is_some_and(|event| event != "message")
        || frame.value.as_str() == Some("[DONE]")
    {
        return Err(ProviderAdapterError::new(
            "Gemini SSE frame uses an unsupported event discriminator",
        ));
    }
    Ok(())
}

struct GeminiNormalizationState {
    tool_names: ProviderToolNameMap,
    events: Vec<ProviderEvent>,
    assistant_id: Option<AssistantItemId>,
    tool_ids: Vec<ToolCallId>,
    finish_reason: Option<String>,
    usage_value: Option<serde_json::Value>,
    rejected_unknown: bool,
    response_id: Option<String>,
    candidate_index: Option<u64>,
    global_part_ordinal: u64,
    native_parts: Vec<serde_json::Value>,
    native_tool_bindings: Vec<ContinuationBinding>,
    explicit_terminal: Option<ProviderTerminal>,
    prompt_blocked: bool,
    safety_rating_blocked: bool,
    continuation_token: Option<String>,
    invalid_continuation_token: bool,
    explicit_wire_ids: HashSet<String>,
    rebind_call_ids: bool,
}

impl GeminiNormalizationState {
    fn new(tools: &[ProviderToolDefinition]) -> Result<Self, ProviderAdapterError> {
        Ok(Self::with_tool_names(
            ProviderToolNameMap::new(tools)?,
            false,
        ))
    }

    fn with_tool_names(tool_names: ProviderToolNameMap, rebind_call_ids: bool) -> Self {
        Self {
            tool_names,
            events: Vec::new(),
            assistant_id: None,
            tool_ids: Vec::new(),
            finish_reason: None,
            usage_value: None,
            rejected_unknown: false,
            response_id: None,
            candidate_index: None,
            global_part_ordinal: 0,
            native_parts: Vec::new(),
            native_tool_bindings: Vec::new(),
            explicit_terminal: None,
            prompt_blocked: false,
            safety_rating_blocked: false,
            continuation_token: None,
            invalid_continuation_token: false,
            explicit_wire_ids: HashSet::new(),
            rebind_call_ids,
        }
    }

    fn process_frame(
        &mut self,
        attempt_id: &ModelAttemptId,
        frame: NativeSseFrame,
    ) -> Result<(), ProviderAdapterError> {
        validate_gemini_frame(&frame)?;
        let object = frame
            .value
            .as_object()
            .ok_or_else(|| ProviderAdapterError::new("Gemini SSE payload is not a JSON object"))?;
        let observed_response_id = object
            .get("responseId")
            .and_then(|value| value.as_str())
            .filter(|observed| !observed.is_empty())
            .ok_or_else(|| ProviderAdapterError::new("Gemini response identity is invalid"))?;
        if self
            .response_id
            .as_deref()
            .is_some_and(|expected| expected != observed_response_id)
        {
            return Err(ProviderAdapterError::new(
                "Gemini response identity changed within an exchange",
            ));
        }
        self.response_id
            .get_or_insert_with(|| observed_response_id.to_owned());
        if let Some(usage) = object.get("usageMetadata") {
            self.usage_value = Some(usage.clone());
        }
        if object.get("modelStatus").is_some() {
            self.events
                .push(optional_diagnostic(attempt_id, "modelStatus")?);
        }
        let prompt_feedback = match object.get("promptFeedback") {
            Some(feedback) => {
                let feedback = feedback.as_object().ok_or_else(|| {
                    ProviderAdapterError::new("Gemini prompt feedback is not an object")
                })?;
                Some(feedback)
            }
            None => None,
        };
        let prompt_block_reason =
            match prompt_feedback.and_then(|feedback| feedback.get("blockReason")) {
                Some(reason) => Some(
                    reason
                        .as_str()
                        .filter(|reason| !reason.is_empty())
                        .ok_or_else(|| {
                            ProviderAdapterError::new("Gemini prompt block reason is invalid")
                        })?,
                ),
                None => None,
            };
        let prompt_safety_blocked = match prompt_feedback {
            Some(feedback) => safety_ratings_blocked(feedback)?,
            None => false,
        };
        let candidates =
            match object.get("candidates") {
                Some(candidates) => Some(candidates.as_array().ok_or_else(|| {
                    ProviderAdapterError::new("Gemini candidates are not an array")
                })?),
                None => None,
            };
        if prompt_block_reason.is_some() || prompt_safety_blocked {
            if candidates.is_some_and(|candidates| !candidates.is_empty()) {
                return Err(ProviderAdapterError::new(
                    "Gemini prompt block contradicts nonempty candidates",
                ));
            }
            discard_provisional_output(&mut self.events);
            self.assistant_id = None;
            self.tool_ids.clear();
            self.prompt_blocked = true;
            self.explicit_terminal = Some(
                ProviderTerminal::refused("Gemini prompt was blocked by a content policy")
                    .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))?,
            );
            return Ok(());
        }
        if self.prompt_blocked || self.safety_rating_blocked {
            if candidates.is_some_and(|candidates| !candidates.is_empty()) {
                return Err(ProviderAdapterError::new(
                    "Gemini candidate lifecycle follows a content-policy terminal",
                ));
            }
            return Ok(());
        }
        let Some(candidates) = candidates else {
            if object.get("usageMetadata").is_some() {
                return Ok(());
            }
            return Err(ProviderAdapterError::new(
                "Gemini response has no candidates",
            ));
        };
        if self.finish_reason.is_some() {
            return Err(ProviderAdapterError::new(
                "Gemini candidate lifecycle follows a terminal finish reason",
            ));
        }
        if candidates.len() != 1 {
            return Err(ProviderAdapterError::new(
                "Gemini normalized contract requires exactly one candidate",
            ));
        }
        let candidate = &candidates[0];
        let candidate_object = candidate
            .as_object()
            .ok_or_else(|| ProviderAdapterError::new("Gemini candidate is not a JSON object"))?;
        let observed_index = match candidate_object.get("index") {
            Some(index) => index
                .as_u64()
                .ok_or_else(|| ProviderAdapterError::new("Gemini candidate index is invalid"))?,
            None => 0,
        };
        if self
            .candidate_index
            .is_some_and(|expected| expected != observed_index)
        {
            return Err(ProviderAdapterError::new(
                "Gemini candidate identity changed within an exchange",
            ));
        }
        self.candidate_index.get_or_insert(observed_index);

        if let Some(token) = candidate_object.get("continuationToken") {
            match token.as_str().filter(|token| !token.is_empty()) {
                Some(token) => self.continuation_token = Some(token.to_owned()),
                None => self.invalid_continuation_token = true,
            }
        }

        let content = match candidate_object.get("content") {
            Some(content) => {
                let content = content.as_object().ok_or_else(|| {
                    ProviderAdapterError::new("Gemini candidate content is not an object")
                })?;
                if content
                    .get("role")
                    .is_some_and(|role| role.as_str() != Some("model"))
                {
                    return Err(ProviderAdapterError::new(
                        "Gemini candidate content shape is invalid",
                    ));
                }
                Some(content)
            }
            None => None,
        };

        if safety_ratings_blocked(candidate_object)? {
            discard_provisional_output(&mut self.events);
            self.assistant_id = None;
            self.tool_ids.clear();
            self.safety_rating_blocked = true;
            self.explicit_terminal = Some(
                ProviderTerminal::refused("Gemini response was blocked by a content policy")
                    .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))?,
            );
            return Ok(());
        }

        if let Some(observed) = candidate
            .get("finishReason")
            .and_then(|value| value.as_str())
        {
            if self.finish_reason.replace(observed.to_owned()).is_some() {
                return Err(ProviderAdapterError::new(
                    "Gemini finish reason was emitted more than once",
                ));
            }
            if is_content_policy_finish_reason(observed) {
                discard_provisional_output(&mut self.events);
                self.assistant_id = None;
                self.tool_ids.clear();
                self.explicit_terminal = Some(
                    ProviderTerminal::refused("Gemini response was blocked by a content policy")
                        .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))?,
                );
                return Ok(());
            }
        }
        let parts = match content.and_then(|content| content.get("parts")) {
            Some(parts) => parts.as_array().map(Vec::as_slice).ok_or_else(|| {
                ProviderAdapterError::new("Gemini candidate parts are not an array")
            })?,
            None => &[],
        };
        self.process_parts(attempt_id, observed_index, parts)
    }

    fn process_parts(
        &mut self,
        attempt_id: &ModelAttemptId,
        observed_index: u64,
        parts: &[serde_json::Value],
    ) -> Result<(), ProviderAdapterError> {
        for part in parts {
            let ordinal = self.global_part_ordinal;
            self.global_part_ordinal = self
                .global_part_ordinal
                .checked_add(1)
                .ok_or_else(|| ProviderAdapterError::new("Gemini part ordinal overflowed"))?;
            let object = part
                .as_object()
                .ok_or_else(|| ProviderAdapterError::new("Gemini content part is not an object"))?;
            let thought = match object.get("thought") {
                Some(value) => value.as_bool().ok_or_else(|| {
                    ProviderAdapterError::new("Gemini thought marker is not a boolean")
                })?,
                None => false,
            };
            let signature_seen = match object.get("thoughtSignature") {
                Some(value) => {
                    if !value.as_str().is_some_and(|value| !value.is_empty()) {
                        return Err(ProviderAdapterError::new(
                            "Gemini thought signature is invalid",
                        ));
                    }
                    true
                }
                None => false,
            };
            let data_fields = GEMINI_PART_DATA_FIELDS
                .iter()
                .filter(|field| object.contains_key(**field))
                .count();
            if data_fields != 1
                || (!object.contains_key("text") && !object.contains_key("functionCall"))
            {
                self.rejected_unknown = true;
                self.events
                    .push(rejected_diagnostic(attempt_id, "unknown_part")?);
                continue;
            }
            let text = object.get("text").and_then(|value| value.as_str());
            let call = object.get("functionCall");
            if text.is_some() && call.is_some() {
                self.rejected_unknown = true;
                self.events
                    .push(rejected_diagnostic(attempt_id, "unknown_part")?);
                continue;
            }
            if let Some(call) = call {
                let call = call.as_object().ok_or_else(|| {
                    ProviderAdapterError::new("Gemini Tool call is not an object")
                })?;
                if thought {
                    self.rejected_unknown = true;
                    self.events
                        .push(rejected_diagnostic(attempt_id, "thought_function_call")?);
                    continue;
                }
                ensure_assistant_item(attempt_id, &mut self.assistant_id, &mut self.events)?;
                let explicit_id = match call.get("id") {
                    Some(id) => Some(id.as_str().filter(|id| !id.is_empty()).ok_or_else(|| {
                        ProviderAdapterError::new("Gemini Tool call identity is invalid")
                    })?),
                    None => None,
                };
                if let Some(id) = explicit_id
                    && !self.explicit_wire_ids.insert(id.to_owned())
                {
                    return Err(ProviderAdapterError::new(
                        "Gemini Tool call wire identity is duplicated",
                    ));
                }
                let id = match explicit_id {
                    Some(id) if !self.rebind_call_ids => ToolCallId::new(id).map_err(|_| {
                        ProviderAdapterError::new("Gemini Tool call identity is invalid")
                    })?,
                    _ => ToolCallId::new(format!(
                        "gemini-{}-{}-{ordinal}",
                        attempt_id.as_str(),
                        observed_index
                    ))
                    .map_err(|_| {
                        ProviderAdapterError::new("generated Gemini Tool call identity is invalid")
                    })?,
                };
                if self.tool_ids.contains(&id) {
                    return Err(ProviderAdapterError::new(
                        "Gemini Tool call identity is duplicated",
                    ));
                }
                let wire_name = call
                    .get("name")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| ProviderAdapterError::new("Gemini Tool call name is missing"))?;
                let name = self.tool_names.canonical_name(wire_name).to_owned();
                let arguments = match call.get("args") {
                    Some(args) if args.is_object() => {
                        serde_json::to_string(args).map_err(|_| {
                            ProviderAdapterError::new(
                                "Gemini Tool call arguments cannot be encoded",
                            )
                        })?
                    }
                    Some(_) => {
                        return Err(ProviderAdapterError::new(
                            "Gemini Tool call arguments are not a JSON object",
                        ));
                    }
                    None => "{}".to_owned(),
                };
                let part_index = self.native_parts.len();
                self.native_parts.push(part.clone());
                self.native_tool_bindings.push(ContinuationBinding {
                    part_index,
                    canonical_id: id.as_str().to_owned(),
                    canonical_name: name.clone(),
                });
                self.events.push(ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: id.clone(),
                    name: name.to_owned(),
                });
                self.events.push(ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: id.clone(),
                    fragment: arguments.clone(),
                });
                self.events.push(ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: id.clone(),
                    arguments,
                });
                self.tool_ids.push(id);
                continue;
            }
            if let Some(text) = text {
                let part_is_material = thought || signature_seen || !text.is_empty();
                self.native_parts.push(part.clone());
                if part_is_material {
                    let id = ensure_assistant_item(
                        attempt_id,
                        &mut self.assistant_id,
                        &mut self.events,
                    )?;
                    if thought || text.is_empty() {
                        continue;
                    }
                    self.events.push(ProviderEvent::AssistantTextDelta {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: id,
                        fragment: text.to_owned(),
                    });
                }
                continue;
            }
            self.rejected_unknown = true;
            self.events
                .push(rejected_diagnostic(attempt_id, "unknown_part")?);
        }
        Ok(())
    }

    fn merge_checkpoint_parts(
        &mut self,
        attempt_id: &ModelAttemptId,
        original_input: &ProviderContinuationInput,
        checkpoints: &[ProviderContinuationCheckpoint],
    ) -> Result<(), ProviderAdapterError> {
        let input = GeminiOriginalInput::decode(original_input)?;
        let names = ProviderToolNameMap::from_canonical_to_wire(input.tool_names);
        let mut merged = Self::with_tool_names(names, true);
        for checkpoint in checkpoints {
            let checkpoint = GeminiCheckpoint::decode(checkpoint)?;
            merged.process_parts(attempt_id, checkpoint.candidate_index, &checkpoint.parts)?;
        }
        merged.process_parts(
            attempt_id,
            self.candidate_index.unwrap_or(0),
            &self.native_parts,
        )?;
        if merged.rejected_unknown {
            return Err(ProviderAdapterError::new(
                "Gemini continuation merged parts are unsupported",
            ));
        }
        let remaining_events = self.events.drain(..).filter(|event| {
            matches!(
                event,
                ProviderEvent::DiagnosticObserved { .. } | ProviderEvent::UsageObserved { .. }
            )
        });
        merged.events.extend(remaining_events);
        self.events = merged.events;
        self.assistant_id = merged.assistant_id;
        self.tool_ids = merged.tool_ids;
        self.native_parts = merged.native_parts;
        self.native_tool_bindings = merged.native_tool_bindings;
        Ok(())
    }

    fn continuation_offer(
        &self,
        request: &ProviderRequest,
        encoded: &EncodedProviderRequest,
        target: &ProviderTargetV1,
        usage: Option<&ProviderUsage>,
    ) -> Result<ProviderContinuationOffer, ProviderAdapterError> {
        let mut tool_name = None;
        for event in &self.events {
            match event {
                ProviderEvent::ToolCallStarted { name, .. } => tool_name = Some(name.as_str()),
                ProviderEvent::ToolCallFinalized {
                    tool_call_id,
                    arguments,
                    ..
                } => {
                    let name = tool_name
                        .take()
                        .expect("Gemini Tool call finalization follows its start");
                    if matches!(
                        ToolProposal::new(tool_call_id.clone(), name, arguments.as_str()),
                        Err(InvalidToolProposal::ArgumentsTooLarge)
                    ) {
                        return Err(ProviderAdapterError::new(
                            "Gemini continuation Tool arguments exceed the limit",
                        ));
                    }
                }
                _ => {}
            }
        }
        let token = self
            .continuation_token
            .as_deref()
            .filter(|_| !self.invalid_continuation_token)
            .ok_or_else(|| {
                ProviderAdapterError::new(
                    "Gemini continuation cannot proceed without a valid token",
                )
            })?;
        let output = usage
            .filter(|usage| usage.finality() == UsageFinality::Final)
            .and_then(ProviderUsage::output_tokens)
            .filter(|output| *output > 0)
            .ok_or_else(|| {
                ProviderAdapterError::new(
                    "Gemini continuation cannot proceed without positive final output usage",
                )
            })?;

        let (input, checkpoints, first) = match request {
            ProviderRequest::NativeContinuation {
                original_input,
                checkpoints,
                ..
            } => (
                GeminiOriginalInput::decode(original_input)?,
                checkpoints.as_slice(),
                false,
            ),
            ProviderRequest::Start { .. } | ProviderRequest::Continue { .. } => {
                let tool_names = encoded.gemini_tool_names().ok_or_else(|| {
                    ProviderAdapterError::new("Gemini continuation request tool map is unavailable")
                })?;
                (
                    GeminiOriginalInput::capture(
                        encoded.body(),
                        target,
                        tool_names.canonical_to_wire().clone(),
                    )?,
                    &[][..],
                    true,
                )
            }
        };
        if !input.target.matches(target) {
            return Err(ProviderAdapterError::new(
                "Gemini continuation target differs from the original request",
            ));
        }
        let maximum = input
            .max_output_tokens()
            .filter(|maximum| *maximum > 65_536)
            .ok_or_else(|| {
                ProviderAdapterError::new(
                    "Gemini continuation requires maxOutputTokens greater than 65536",
                )
            })?;
        let mut total = output;
        for previous in checkpoints {
            let previous = GeminiCheckpoint::decode(previous)?;
            if previous.token == token {
                return Err(ProviderAdapterError::new(
                    "Gemini continuation token repeats an earlier checkpoint",
                ));
            }
            total = total.checked_add(previous.output_tokens).ok_or_else(|| {
                ProviderAdapterError::new("Gemini continuation output usage overflowed")
            })?;
        }
        if total >= maximum {
            return Err(ProviderAdapterError::new(
                "Gemini continuation exhausted the original output limit",
            ));
        }
        input.request_with_token(token)?;
        let checkpoint = GeminiCheckpoint::new(
            self.native_parts.clone(),
            self.response_id.clone().ok_or_else(|| {
                ProviderAdapterError::new("Gemini continuation response identity is unavailable")
            })?,
            self.candidate_index.ok_or_else(|| {
                ProviderAdapterError::new("Gemini continuation candidate identity is unavailable")
            })?,
            token.to_owned(),
            output,
        )
        .into_opaque()?;
        let original_input = if first {
            Some(input.into_opaque()?)
        } else {
            None
        };
        Ok(ProviderContinuationOffer {
            original_input,
            checkpoint,
        })
    }

    fn finish(
        mut self,
        adapter_target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        transport_end: NativeTransportEnd,
        malformed_tail: bool,
        dispatch: Option<(&ProviderRequest, &EncodedProviderRequest, &ProviderTargetV1)>,
        reported: ReportedModel,
    ) -> Result<Vec<ProviderEvent>, ProviderAdapterError> {
        let clean_terminal_body = transport_end == NativeTransportEnd::CleanEof && !malformed_tail;
        let usage_is_final = self.finish_reason.is_some() && clean_terminal_body;
        let usage = self
            .usage_value
            .as_ref()
            .map(|value| gemini_usage(value, usage_is_final))
            .transpose()?
            .flatten();
        let different_model = !reported.consistent()
            || reported.model().is_some_and(|model| {
                gemini_model_id(model.as_str()) != gemini_model_id(adapter_target.model().as_str())
            });
        // A checkpoint, Tool call or signature depends on the exact model.
        if different_model
            && !(reported.consistent()
                && clean_terminal_body
                && self.finish_reason.as_deref() == Some("STOP")
                && !matches!(
                    dispatch,
                    Some((ProviderRequest::NativeContinuation { .. }, _, _))
                )
                && self.continuation_token.is_none()
                && !self.invalid_continuation_token
                && !self.native_parts.is_empty()
                && self.native_parts.iter().all(|part| {
                    part.get("text").is_some()
                        && part.get("thoughtSignature").is_none()
                        && part.get("thought").and_then(serde_json::Value::as_bool) != Some(true)
                }))
        {
            return Ok(reported.attach(
                adapter_target,
                model_mismatch_events(attempt_id, transport_end, "gemini_model_mismatch", usage),
            ));
        }
        if let Some(usage) = &usage {
            self.events.push(ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage: usage.clone(),
            });
        }

        if clean_terminal_body
            && self.finish_reason.as_deref() == Some("STOP")
            && !self.rejected_unknown
            && self.explicit_terminal.is_none()
            && let Some((
                ProviderRequest::NativeContinuation {
                    original_input,
                    checkpoints,
                    ..
                },
                _,
                _,
            )) = dispatch
            && let Err(_error) =
                self.merge_checkpoint_parts(attempt_id, original_input, checkpoints)
        {
            self.events.retain(|event| {
                matches!(
                    event,
                    ProviderEvent::DiagnosticObserved { .. } | ProviderEvent::UsageObserved { .. }
                )
            });
            self.events.push(rejected_diagnostic(
                attempt_id,
                "gemini_merged_parts_rejected",
            )?);
            self.rejected_unknown = true;
        }

        let continuation_reason = if clean_terminal_body
            && self.finish_reason.as_deref() == Some("CONTINUATION")
            && !self.rejected_unknown
            && self.explicit_terminal.is_none()
        {
            let offer = match dispatch {
                Some((request, encoded, target)) => {
                    self.continuation_offer(request, encoded, target, usage.as_ref())
                }
                None => Err(ProviderAdapterError::new(
                    "Gemini continuation requires its encoded original request",
                )),
            };
            match offer {
                Ok(offer) => {
                    self.events.push(ProviderEvent::ContinuationOffered {
                        attempt_id: attempt_id.clone(),
                        offer,
                    });
                    Some("Gemini response requires continuation")
                }
                Err(error) => Some(error.detail()),
            }
        } else {
            None
        };
        let completed = self.finish_reason.as_deref() == Some("STOP")
            && clean_terminal_body
            && !self.rejected_unknown
            && (self.assistant_id.is_some() || !self.tool_ids.is_empty());
        let terminal = if self.rejected_unknown {
            classified_failure("unsupported_lifecycle")
        } else if let Some(terminal) = self.explicit_terminal {
            terminal
        } else if completed {
            if let Some(id) = &self.assistant_id {
                if !different_model && !self.native_parts.is_empty() {
                    self.events.push(assistant_continuation_event(
                        adapter_target,
                        attempt_id,
                        id,
                        encode_continuation(
                            attempt_id,
                            self.native_parts,
                            self.native_tool_bindings,
                        )?,
                    ));
                }
                self.events.push(ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: id.clone(),
                });
            }
            self.events.push(ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: self.assistant_id.iter().cloned().collect(),
                tool_call_ids: self.tool_ids,
            });
            ProviderTerminal::completed()
        } else {
            match self.finish_reason.as_deref() {
                Some("CONTINUATION") if clean_terminal_body => ProviderTerminal::incomplete(
                    continuation_reason.unwrap_or("Gemini response requires continuation"),
                )
                .map_err(|_| ProviderAdapterError::new("invalid incomplete reason"))?,
                Some("MAX_TOKENS") if clean_terminal_body => {
                    ProviderTerminal::incomplete("Gemini response reached its token limit")
                        .map_err(|_| ProviderAdapterError::new("invalid incomplete reason"))?
                }
                Some(reason) if is_content_policy_finish_reason(reason) => {
                    ProviderTerminal::refused("Gemini response was blocked by a content policy")
                        .map_err(|_| ProviderAdapterError::new("invalid refusal reason"))?
                }
                Some(
                    "MALFORMED_FUNCTION_CALL"
                    | "UNEXPECTED_TOOL_CALL"
                    | "TOO_MANY_TOOL_CALLS"
                    | "MISSING_THOUGHT_SIGNATURE",
                ) => classified_failure("invalid_function_call"),
                Some("STOP" | "CONTINUATION" | "MAX_TOKENS") | None => {
                    terminal_for_missing_proof(transport_end)
                }
                Some(other) => classified_failure(other),
            }
        };
        if terminal.outcome() != codepursuit_core::ModelAttemptOutcome::Completed {
            crate::common::discard_unfinished_tools(&mut self.events);
        }
        self.events.push(ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        });
        self.events.push(ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal,
        });
        Ok(reported.attach(adapter_target, self.events))
    }
}

impl NativeProviderRequestEncoder for GeminiGenerateContentAdapter {
    fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<crate::NativeReasoningEffort>,
        anthropic_thinking: Option<crate::AnthropicThinking>,
        gemini_thinking: Option<GeminiThinking>,
    ) -> Result<(), ProviderAdapterError> {
        if anthropic_thinking.is_some() {
            return Err(ProviderAdapterError::new(
                "Anthropic thinking control is not available on this Provider",
            ));
        }
        if effort.is_some() {
            return Err(ProviderAdapterError::new(
                "Native reasoning-effort control is not connected in CodePursuit for this Provider",
            ));
        }
        self.thinking = gemini_thinking;
        self.target = self.target.with_model(model);
        Ok(())
    }

    fn encode_request(
        &self,
        request: &ProviderRequest,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<EncodedProviderRequest, ProviderAdapterError> {
        if let ProviderRequest::NativeContinuation {
            original_input,
            checkpoints,
            ..
        } = request
        {
            let input = GeminiOriginalInput::decode(original_input)?;
            if !input.target.matches(&self.target) {
                return Err(ProviderAdapterError::new(
                    "Gemini continuation target differs from the original request",
                ));
            }
            let latest = checkpoints.last().ok_or_else(|| {
                ProviderAdapterError::new("Gemini continuation has no source checkpoint")
            })?;
            let checkpoint = GeminiCheckpoint::decode(latest)?;
            let body = input.request_with_token(&checkpoint.token)?;
            return Ok(EncodedProviderRequest::gemini_continuation(
                body,
                ProviderToolNameMap::from_canonical_to_wire(input.tool_names),
                self.target.clone(),
            ));
        }
        encode_gemini_request(
            &self.target,
            &self.tools,
            request,
            self.thinking.as_ref(),
            max_output_tokens,
        )
    }
}

impl NativeProviderAdapter for GeminiGenerateContentAdapter {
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
        ProviderContextBudgetConsumer::gemini(
            self.target.clone(),
            self.tools.clone(),
            self.thinking.clone(),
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
        GeminiLivePreview::new(self, attempt_id, None)
            .ok()
            .map(|preview| Box::new(preview) as Box<dyn NativeProviderLivePreview>)
    }

    fn live_preview_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
    ) -> Option<Box<dyn NativeProviderLivePreview>> {
        let names = match request {
            ProviderRequest::NativeContinuation { original_input, .. } => {
                let input = GeminiOriginalInput::decode(original_input).ok()?;
                Some(ProviderToolNameMap::from_canonical_to_wire(
                    input.tool_names,
                ))
            }
            _ => None,
        };
        GeminiLivePreview::new(self, attempt_id, names)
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
            .unwrap_or_else(|_| {
                protocol_failure_events(
                    attempt_id,
                    transport_end,
                    "gemini_native_protocol_rejected",
                )
            })
    }

    fn normalize_for_encoded_request(
        &self,
        request: &ProviderRequest,
        encoded: &EncodedProviderRequest,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        encoded
            .require_target(target)
            .and_then(|()| {
                self.normalize_checked(
                    attempt_id,
                    chunks,
                    transport_end,
                    Some((request, encoded, target)),
                )
            })
            .unwrap_or_else(|_| {
                protocol_failure_events(
                    attempt_id,
                    transport_end,
                    "gemini_native_protocol_rejected",
                )
            })
    }
}

struct GeminiLivePreview {
    attempt_id: ModelAttemptId,
    decoder: NativeSseDecoder,
    state: GeminiNormalizationState,
    next_chunk: usize,
    failed: bool,
}

impl GeminiLivePreview {
    fn new(
        adapter: &GeminiGenerateContentAdapter,
        attempt_id: &ModelAttemptId,
        tool_names: Option<ProviderToolNameMap>,
    ) -> Result<Self, ProviderAdapterError> {
        Ok(Self {
            attempt_id: attempt_id.clone(),
            decoder: NativeSseDecoder::new(),
            state: match tool_names {
                Some(tool_names) => GeminiNormalizationState::with_tool_names(tool_names, false),
                None => GeminiNormalizationState::new(&adapter.tools)?,
            },
            next_chunk: 0,
            failed: false,
        })
    }
}

impl NativeProviderLivePreview for GeminiLivePreview {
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
            events.append(&mut self.state.events);
        }
        self.next_chunk = chunks.len();
        Some(events)
    }
}

fn discard_provisional_output(events: &mut Vec<ProviderEvent>) {
    events.retain(|event| matches!(event, ProviderEvent::DiagnosticObserved { .. }));
}

fn ensure_assistant_item(
    attempt_id: &ModelAttemptId,
    assistant_id: &mut Option<AssistantItemId>,
    events: &mut Vec<ProviderEvent>,
) -> Result<AssistantItemId, ProviderAdapterError> {
    if let Some(id) = assistant_id {
        return Ok(id.clone());
    }
    let id = AssistantItemId::new(format!("{}-assistant", attempt_id.as_str())).map_err(|_| {
        ProviderAdapterError::new("normalized Gemini assistant item identity is invalid")
    })?;
    events.push(ProviderEvent::AssistantItemStarted {
        attempt_id: attempt_id.clone(),
        assistant_item_id: id.clone(),
    });
    *assistant_id = Some(id.clone());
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
        .map_err(|_| ProviderAdapterError::new("invalid Gemini diagnostic event type"))?,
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
        .map_err(|_| ProviderAdapterError::new("invalid Gemini diagnostic event type"))?,
    })
}

fn is_content_policy_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY"
            | "RECITATION"
            | "LANGUAGE"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "IMAGE_RECITATION"
            | "ESCALATION"
    )
}

fn safety_ratings_blocked(
    value: &serde_json::Map<String, serde_json::Value>,
) -> Result<bool, ProviderAdapterError> {
    let Some(ratings) = value.get("safetyRatings") else {
        return Ok(false);
    };
    let ratings = ratings
        .as_array()
        .ok_or_else(|| ProviderAdapterError::new("Gemini safety ratings are not an array"))?;
    for rating in ratings {
        let rating = rating
            .as_object()
            .ok_or_else(|| ProviderAdapterError::new("Gemini safety rating is not an object"))?;
        for field in ["category", "probability"] {
            if !rating
                .get(field)
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.is_empty())
            {
                return Err(ProviderAdapterError::new(
                    "Gemini safety rating is incomplete",
                ));
            }
        }
        if let Some(blocked) = rating.get("blocked") {
            let blocked = blocked.as_bool().ok_or_else(|| {
                ProviderAdapterError::new("Gemini safety blocked flag is not a boolean")
            })?;
            if blocked {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn gemini_usage(
    value: &serde_json::Value,
    final_usage: bool,
) -> Result<Option<ProviderUsage>, ProviderAdapterError> {
    let input = value
        .get("promptTokenCount")
        .and_then(|value| value.as_u64());
    let tool_input = value
        .get("toolUsePromptTokenCount")
        .and_then(|value| value.as_u64());
    let output = value
        .get("candidatesTokenCount")
        .and_then(|value| value.as_u64());
    let total = value
        .get("totalTokenCount")
        .and_then(|value| value.as_u64());
    let cached = value
        .get("cachedContentTokenCount")
        .and_then(|value| value.as_u64());
    let reasoning = value
        .get("thoughtsTokenCount")
        .and_then(|value| value.as_u64());
    let input = match (input, tool_input) {
        (Some(input), Some(tool_input)) => {
            Some(input.checked_add(tool_input).ok_or_else(|| {
                ProviderAdapterError::new("Gemini usage counters are inconsistent")
            })?)
        }
        (input, _) => input,
    };
    let output = match (output, reasoning) {
        (Some(output), Some(reasoning)) => {
            Some(output.checked_add(reasoning).ok_or_else(|| {
                ProviderAdapterError::new("Gemini usage counters are inconsistent")
            })?)
        }
        (output, _) => output,
    };
    if [input, output, total, cached, reasoning]
        .into_iter()
        .all(|value| value.is_none())
    {
        return Ok(None);
    }
    ProviderUsage::new(
        UsageSource::ProviderReported,
        if final_usage {
            UsageFinality::Final
        } else {
            UsageFinality::Provisional
        },
        input,
        output,
        cached,
        reasoning,
        total,
    )
    .map(Some)
    .map_err(|_| ProviderAdapterError::new("Gemini usage counters are inconsistent"))
}
