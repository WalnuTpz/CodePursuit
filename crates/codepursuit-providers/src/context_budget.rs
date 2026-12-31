use crate::request::{
    ProviderToolDefinition, chat_completions_value, gemini_value, openai_responses_value,
};
use crate::{AnthropicMessagesAdapter, GeminiThinking, NativeReasoningEffort};
use codepursuit_core::{
    CompiledContext, ContextBudgetAssessment, ContextBudgetConsumer, ContextBudgetError,
    ContextBudgetMode, ContextEstimateSource, ContextInputSample, ContextRequestEstimate,
    ContextRequestPrefix, ContextReserveSource, ModelContextLimits, ProviderServiceTier,
    ProviderTargetV1,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{BufWriter, Write};
use std::num::NonZeroU32;

#[derive(Debug, Clone)]
pub(crate) enum RequestPayloadKind {
    Chat {
        target: ProviderTargetV1,
        tools: Vec<ProviderToolDefinition>,
        include_usage: bool,
        extras: Vec<(&'static str, Value)>,
    },
    OpenAi {
        target: ProviderTargetV1,
        tools: Vec<ProviderToolDefinition>,
        reasoning_effort: Option<NativeReasoningEffort>,
        service_tier: Option<ProviderServiceTier>,
    },
    Anthropic(AnthropicMessagesAdapter),
    Gemini {
        target: ProviderTargetV1,
        tools: Vec<ProviderToolDefinition>,
        thinking: Option<GeminiThinking>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderContextBudgetConsumer {
    kind: RequestPayloadKind,
    max_output_tokens: Option<NonZeroU32>,
    limits: Option<ModelContextLimits>,
}

impl ProviderContextBudgetConsumer {
    pub(crate) fn new(
        kind: RequestPayloadKind,
        max_output_tokens: Option<NonZeroU32>,
        limits: Option<ModelContextLimits>,
    ) -> Result<Self, ContextBudgetError> {
        let consumer = Self {
            kind,
            max_output_tokens,
            limits,
        };
        consumer.input_ceiling()?;
        Ok(consumer)
    }

    pub(crate) fn chat(
        target: ProviderTargetV1,
        tools: Vec<ProviderToolDefinition>,
        include_usage: bool,
        extras: Vec<(&'static str, Value)>,
        max_output_tokens: Option<NonZeroU32>,
        limits: Option<ModelContextLimits>,
    ) -> Result<Self, ContextBudgetError> {
        Self::new(
            RequestPayloadKind::Chat {
                target,
                tools,
                include_usage,
                extras,
            },
            max_output_tokens,
            limits,
        )
    }

    pub(crate) fn openai(
        target: ProviderTargetV1,
        tools: Vec<ProviderToolDefinition>,
        reasoning_effort: Option<NativeReasoningEffort>,
        service_tier: Option<ProviderServiceTier>,
        max_output_tokens: Option<NonZeroU32>,
        limits: Option<ModelContextLimits>,
    ) -> Result<Self, ContextBudgetError> {
        Self::new(
            RequestPayloadKind::OpenAi {
                target,
                tools,
                reasoning_effort,
                service_tier,
            },
            max_output_tokens,
            limits,
        )
    }

    pub(crate) fn anthropic(
        adapter: AnthropicMessagesAdapter,
        max_output_tokens: Option<NonZeroU32>,
        limits: Option<ModelContextLimits>,
    ) -> Result<Self, ContextBudgetError> {
        Self::new(
            RequestPayloadKind::Anthropic(adapter),
            max_output_tokens,
            limits,
        )
    }

    pub(crate) fn gemini(
        target: ProviderTargetV1,
        tools: Vec<ProviderToolDefinition>,
        thinking: Option<GeminiThinking>,
        max_output_tokens: Option<NonZeroU32>,
        limits: Option<ModelContextLimits>,
    ) -> Result<Self, ContextBudgetError> {
        Self::new(
            RequestPayloadKind::Gemini {
                target,
                tools,
                thinking,
            },
            max_output_tokens,
            limits,
        )
    }

    fn output_reserve(&self) -> Result<(Option<u64>, ContextReserveSource), ContextBudgetError> {
        let actual = self.max_output_tokens;
        let Some(limits) = &self.limits else {
            return Ok(actual
                .map(|value| {
                    (
                        Some(u64::from(value.get())),
                        ContextReserveSource::RequestCap,
                    )
                })
                .unwrap_or((None, ContextReserveSource::Unknown)));
        };
        if let (Some(actual), Some(maximum)) = (actual, limits.output_tokens())
            && u64::from(actual.get()) > maximum
        {
            return Err(ContextBudgetError::InvalidConfiguration(format!(
                "request output cap {} exceeds the model output limit {maximum}",
                actual.get()
            )));
        }
        if let Some(actual) = actual {
            return Ok((
                Some(u64::from(actual.get())),
                ContextReserveSource::RequestCap,
            ));
        }
        Ok(limits
            .output_tokens()
            .map(|value| (Some(value), ContextReserveSource::KnownOutputLimit))
            .unwrap_or((None, ContextReserveSource::Unknown)))
    }

    fn input_ceiling(
        &self,
    ) -> Result<(Option<u64>, Option<u64>, ContextReserveSource), ContextBudgetError> {
        let (reserve, reserve_source) = self.output_reserve()?;
        let Some(limits) = &self.limits else {
            return Ok((None, reserve, reserve_source));
        };
        let from_context = match (limits.context_tokens(), reserve) {
            (Some(context), Some(reserve)) if context > reserve => Some(context - reserve),
            (Some(_), Some(_)) => {
                return Err(ContextBudgetError::InvalidConfiguration(
                    "model context limit does not leave room for the output reserve".to_owned(),
                ));
            }
            (Some(_), None) => None,
            (None, _) => None,
        };
        let ceiling = match (limits.input_tokens(), from_context) {
            (Some(input), Some(context)) => Some(input.min(context)),
            (Some(input), None) => Some(input),
            (None, Some(context)) => Some(context),
            (None, None) => None,
        };
        Ok((ceiling, reserve, reserve_source))
    }

    fn payload(&self, context: &CompiledContext) -> Result<Value, ContextBudgetError> {
        match &self.kind {
            RequestPayloadKind::Chat {
                target,
                tools,
                include_usage,
                extras,
            } => chat_completions_value(
                target,
                tools,
                context,
                self.max_output_tokens,
                *include_usage,
                extras.clone(),
            ),
            RequestPayloadKind::OpenAi {
                target,
                tools,
                reasoning_effort,
                service_tier,
            } => openai_responses_value(
                target,
                tools,
                context,
                self.max_output_tokens,
                reasoning_effort.as_ref(),
                service_tier.as_ref(),
            ),
            RequestPayloadKind::Anthropic(adapter) => {
                adapter.request_value(context, self.max_output_tokens)
            }
            RequestPayloadKind::Gemini {
                target,
                tools,
                thinking,
            } => gemini_value(
                target,
                tools,
                context,
                thinking.as_ref(),
                self.max_output_tokens,
            ),
        }
        .map_err(|error| ContextBudgetError::Encoding(error.to_string()))
    }
}

impl ContextBudgetConsumer for ProviderContextBudgetConsumer {
    fn assess(
        &self,
        context: &CompiledContext,
    ) -> Result<ContextBudgetAssessment, ContextBudgetError> {
        self.assess_with_sample(context, None)
    }

    fn assess_with_sample(
        &self,
        context: &CompiledContext,
        sample: Option<&ContextInputSample>,
    ) -> Result<ContextBudgetAssessment, ContextBudgetError> {
        let value = self.payload(context)?;
        let estimate = estimate_payload(&value)?;
        let (input_ceiling, reserve, reserve_source) = self.input_ceiling()?;
        let (target, field) = match &self.kind {
            RequestPayloadKind::Chat { target, .. } => (target, "messages"),
            RequestPayloadKind::Anthropic(adapter) => (adapter.target(), "messages"),
            RequestPayloadKind::OpenAi { target, .. } => (target, "input"),
            RequestPayloadKind::Gemini { target, .. } => (target, "contents"),
        };
        let measured = measure_request(value, target, context, field, estimate, sample)?;
        let local = (
            estimate.tokens,
            ContextEstimateSource::LocalRequestHeuristic,
            None,
        );
        let (tokens, source, measured_prefix_tokens) = match measured.matched {
            Some(previous) => {
                // The old estimate always comes from the raw heuristic, even
                // when the previous dispatch was itself calibrated.
                // Runs of tabs and newlines expand on the wire. Apply the
                // whitespace heuristic's minimum density to added bytes only.
                let added_bytes = measured
                    .bytes
                    .checked_sub(previous.request_bytes)
                    .ok_or_else(|| {
                        ContextBudgetError::Encoding("inconsistent request prefix size".to_owned())
                    })?;
                let added = estimate
                    .tokens
                    .checked_sub(previous.local_tokens)
                    .ok_or_else(|| {
                        ContextBudgetError::Encoding(
                            "inconsistent request prefix estimate".to_owned(),
                        )
                    })?
                    .max(added_bytes.div_ceil(4) as u64);
                // An unrepresentable provider count cannot calibrate this
                // request. The local estimate and byte budget remain usable.
                previous
                    .input_tokens
                    .checked_add(added)
                    .map_or(local, |tokens| {
                        (
                            tokens,
                            ContextEstimateSource::ProviderInputPlusDelta,
                            Some(previous.input_tokens),
                        )
                    })
            }
            None => local,
        };
        Ok(ContextBudgetAssessment::new(
            tokens,
            input_ceiling,
            reserve,
            reserve_source,
            self.limits.as_ref().map(ModelContextLimits::source),
            estimate.opaque_proxy_tokens,
            estimate.image_count != 0,
        )
        .with_estimate_source(source)
        .with_request_estimate(ContextRequestEstimate {
            context_window_tokens: self
                .limits
                .as_ref()
                .and_then(ModelContextLimits::context_tokens),
            request_bytes: measured.bytes,
            transport_limit_bytes: crate::common::MAX_NATIVE_REQUEST_BYTES,
            local_tokens: estimate.tokens,
            measured_prefix_tokens,
            prefix: measured.prefix,
        }))
    }
}

// Count exactly the JSON bytes used by EncodedProviderRequest, without
// allocating a second copy of an image or retaining the request body.
struct RequestMeter {
    bytes: usize,
    digest: Option<Sha256>,
}

impl Write for RequestMeter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes += buf.len();
        if let Some(digest) = &mut self.digest {
            digest.update(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct RequestMeasurement<'a> {
    bytes: usize,
    prefix: Option<ContextRequestPrefix>,
    matched: Option<&'a ContextInputSample>,
}

fn measure_request<'a>(
    mut value: Value,
    target: &ProviderTargetV1,
    context: &CompiledContext,
    field: &str,
    estimate: Estimate,
    sample: Option<&'a ContextInputSample>,
) -> Result<RequestMeasurement<'a>, ContextBudgetError> {
    let epoch = context.epoch();
    let comparable =
        context.budget_mode() == ContextBudgetMode::Normal && estimate.opaque_proxy_tokens == 0;
    let connection = target.connection_digest();
    let mut candidate = sample.filter(|s| {
        comparable
            && s.prefix.connection == connection
            && &s.prefix.model == target.model()
            && s.prefix.epoch == epoch
    });
    let messages = std::mem::take(
        value
            .get_mut(field)
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                ContextBudgetError::Encoding(format!("missing request array {field}"))
            })?,
    );
    // Hash the envelope with an empty array first. Its two brackets already
    // count toward the wire size. Appending comma-separated items preserves
    // that exact byte count and lets us compare a prefix in a single pass.
    let mut writer = BufWriter::new(RequestMeter {
        bytes: 0,
        // The prefix hash covers the exact image contents. Include the full
        // request's image count too, so a match proves there are no new
        // images in the suffix whose base64 would enter the byte floor.
        digest: comparable.then(|| Sha256::new().chain_update(estimate.image_count.to_le_bytes())),
    });
    let encoding = |err: serde_json::Error| ContextBudgetError::Encoding(err.to_string());
    let io_error = |err: std::io::Error| ContextBudgetError::Encoding(err.to_string());
    serde_json::to_writer(&mut writer, &value).map_err(encoding)?;
    let mut matched = None;
    for index in 0..=messages.len() {
        if let Some(previous) = candidate.take_if(|s| s.prefix.items == index) {
            writer.flush().map_err(io_error)?;
            if let Some(hash) = writer.get_ref().digest.as_ref() {
                let fingerprint: [u8; 32] = hash.clone().finalize().into();
                if previous.prefix.fingerprint == fingerprint {
                    matched = Some(previous);
                }
            }
        }
        let Some(item) = messages.get(index) else {
            break;
        };
        if index != 0 {
            writer.write_all(b",").map_err(io_error)?;
        }
        serde_json::to_writer(&mut writer, item).map_err(encoding)?;
    }
    let meter = writer
        .into_inner()
        .map_err(|err| io_error(err.into_error()))?;
    let prefix = meter.digest.map(|digest| ContextRequestPrefix {
        connection,
        model: target.model().clone(),
        epoch,
        items: messages.len(),
        fingerprint: digest.finalize().into(),
    });
    Ok(RequestMeasurement {
        bytes: meter.bytes,
        prefix,
        matched,
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Estimate {
    tokens: u64,
    opaque_proxy_tokens: u64,
    image_count: usize,
}

impl Estimate {
    fn add(self, other: Self) -> Result<Self, ContextBudgetError> {
        Ok(Self {
            tokens: self.tokens.checked_add(other.tokens).ok_or_else(|| {
                ContextBudgetError::Encoding("request estimate overflow".to_owned())
            })?,
            opaque_proxy_tokens: self
                .opaque_proxy_tokens
                .checked_add(other.opaque_proxy_tokens)
                .ok_or_else(|| {
                    ContextBudgetError::Encoding("opaque estimate overflow".to_owned())
                })?,
            image_count: self.image_count + other.image_count,
        })
    }
}

const REQUEST_CONTENT_FIELDS: [&str; 7] = [
    "system",
    "systemInstruction",
    "instructions",
    "messages",
    "input",
    "contents",
    "tools",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EstimateScope {
    Generic,
    Root,
    Tool,
    Messages,
    Message,
    MessageContent,
    ContentBlock,
    OpenAiInput,
    OpenAiInputItem,
    GeminiContents,
    GeminiContent,
    GeminiParts,
    GeminiPart,
    GeminiFunctionResponse,
}

fn estimate_payload(value: &Value) -> Result<Estimate, ContextBudgetError> {
    estimate_value(value, EstimateScope::Root)
}

#[cfg(test)]
pub(crate) fn estimate_payload_tokens(value: &Value) -> Result<u64, ContextBudgetError> {
    estimate_payload(value).map(|estimate| estimate.tokens)
}

fn estimate_value(value: &Value, scope: EstimateScope) -> Result<Estimate, ContextBudgetError> {
    match value {
        Value::Null | Value::Bool(_) => Ok(Estimate {
            tokens: 1,
            ..Estimate::default()
        }),
        Value::Number(number) => estimate_text(&number.to_string()),
        Value::String(text) => Ok(estimate_text(text)?),
        Value::Array(values) => {
            let child_scope = match scope {
                EstimateScope::Messages => EstimateScope::Message,
                EstimateScope::Tool => EstimateScope::Tool,
                EstimateScope::MessageContent => EstimateScope::ContentBlock,
                EstimateScope::OpenAiInput => EstimateScope::OpenAiInputItem,
                EstimateScope::GeminiContents => EstimateScope::GeminiContent,
                EstimateScope::GeminiParts => EstimateScope::GeminiPart,
                _ => EstimateScope::Generic,
            };
            values.iter().try_fold(
                Estimate {
                    tokens: 2,
                    ..Estimate::default()
                },
                |total, value| total.add(estimate_value(value, child_scope)?),
            )
        }
        Value::Object(object) => estimate_object(object, scope),
    }
}

fn estimate_object(
    object: &serde_json::Map<String, Value>,
    scope: EstimateScope,
) -> Result<Estimate, ContextBudgetError> {
    let mut total = Estimate {
        tokens: 4,
        ..Estimate::default()
    };
    let object_type = object.get("type").and_then(Value::as_str);
    let openai_native = scope == EstimateScope::OpenAiInputItem
        && object_type == Some("reasoning")
        && object.contains_key("encrypted_content");
    let anthropic_native = scope == EstimateScope::ContentBlock
        && object_type == Some("thinking")
        && object.contains_key("signature");
    let gemini_native = scope == EstimateScope::GeminiPart
        && object.contains_key("thoughtSignature")
        && (object.contains_key("text") || object.contains_key("functionCall"));
    let openai_image = scope == EstimateScope::ContentBlock
        && matches!(object_type, Some("image_url") | Some("input_image"))
        && object.contains_key("image_url");
    let anthropic_image = scope == EstimateScope::ContentBlock
        && object_type == Some("image")
        && object.contains_key("source");
    let gemini_image = scope == EstimateScope::GeminiPart
        && object.contains_key("inlineData")
        && object
            .get("inlineData")
            .and_then(Value::as_object)
            .is_some_and(|inline| {
                inline.get("mimeType").and_then(Value::as_str).is_some()
                    && inline.get("data").and_then(Value::as_str).is_some()
            });
    for (key, value) in object {
        if scope == EstimateScope::Root && !REQUEST_CONTENT_FIELDS.contains(&key.as_str()) {
            continue;
        }
        total = total.add(estimate_text(key)?)?;
        let estimate = match scope {
            EstimateScope::Root => match key.as_str() {
                "tools" => estimate_value(value, EstimateScope::Tool)?,
                "messages" => estimate_value(value, EstimateScope::Messages)?,
                "input" => estimate_value(value, EstimateScope::OpenAiInput)?,
                "contents" => estimate_value(value, EstimateScope::GeminiContents)?,
                "systemInstruction" => estimate_value(value, EstimateScope::GeminiContent)?,
                _ => estimate_value(value, EstimateScope::Generic)?,
            },
            EstimateScope::Tool if matches!(key.as_str(), "function" | "functionDeclarations") => {
                estimate_value(value, EstimateScope::Tool)?
            }
            EstimateScope::Tool if key == "description" => match value {
                Value::String(text) => estimate_string(text, true)?,
                _ => estimate_value(value, EstimateScope::Generic)?,
            },
            EstimateScope::Message if key == "content" => {
                estimate_value(value, EstimateScope::MessageContent)?
            }
            EstimateScope::OpenAiInputItem if key == "content" => {
                estimate_value(value, EstimateScope::MessageContent)?
            }
            EstimateScope::OpenAiInputItem
                if object_type == Some("function_call_output") && key == "output" =>
            {
                estimate_value(value, EstimateScope::MessageContent)?
            }
            EstimateScope::ContentBlock
                if object_type == Some("tool_result") && key == "content" =>
            {
                estimate_value(value, EstimateScope::MessageContent)?
            }
            EstimateScope::GeminiContent if key == "parts" => {
                estimate_value(value, EstimateScope::GeminiParts)?
            }
            EstimateScope::GeminiPart if key == "functionResponse" => {
                estimate_value(value, EstimateScope::GeminiFunctionResponse)?
            }
            EstimateScope::GeminiFunctionResponse if key == "parts" => {
                estimate_value(value, EstimateScope::GeminiParts)?
            }
            EstimateScope::OpenAiInputItem if openai_native && key == "encrypted_content" => {
                opaque_value(value)?
            }
            EstimateScope::ContentBlock if anthropic_native && key == "signature" => {
                opaque_value(value)?
            }
            EstimateScope::ContentBlock
                if object_type == Some("redacted_thinking") && key == "data" =>
            {
                // Keep the previous local cost of this field. It is opaque, so
                // a later provider count cannot calibrate ordinary text with it.
                let mut redacted = estimate_value(value, EstimateScope::Generic)?;
                redacted.opaque_proxy_tokens = redacted.tokens;
                redacted
            }
            EstimateScope::GeminiPart if gemini_native && key == "thoughtSignature" => {
                opaque_value(value)?
            }
            EstimateScope::ContentBlock if openai_image && key == "image_url" => {
                image_carrier(value)?
            }
            EstimateScope::ContentBlock if anthropic_image && key == "source" => {
                image_carrier(value)?
            }
            EstimateScope::GeminiPart if gemini_image && key == "inlineData" => {
                image_carrier(value)?
            }
            _ => estimate_value(value, EstimateScope::Generic)?,
        };
        total = total.add(estimate)?;
    }
    Ok(total)
}

fn opaque_value(value: &Value) -> Result<Estimate, ContextBudgetError> {
    match value {
        Value::String(text) => Ok(opaque_estimate(text)),
        _ => estimate_value(value, EstimateScope::Generic),
    }
}

fn image_carrier(value: &Value) -> Result<Estimate, ContextBudgetError> {
    match value {
        Value::String(_) => Ok(Estimate {
            image_count: 1,
            ..Estimate::default()
        }),
        Value::Object(object) => {
            let mut total = Estimate {
                tokens: 4,
                image_count: 1,
                ..Estimate::default()
            };
            for (key, value) in object {
                total = total.add(estimate_text(key)?)?;
                if matches!(key.as_str(), "data" | "url") && value.is_string() {
                    continue;
                }
                total = total.add(estimate_value(value, EstimateScope::Generic)?)?;
            }
            Ok(total)
        }
        _ => estimate_value(value, EstimateScope::Generic),
    }
}

fn estimate_text(text: &str) -> Result<Estimate, ContextBudgetError> {
    estimate_string(text, false)
}

fn estimate_string(text: &str, tool_description: bool) -> Result<Estimate, ContextBudgetError> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut tokens = 0u64;
    let mut next_word_start = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_alphanumeric() {
            let mut start = index;
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_alphanumeric() {
                index += 1;
            }
            // In tool prose, group a single separating space with the next
            // plain word. Keep the three-byte units and all other whitespace.
            if tool_description
                && (start == 0 || bytes[start - 1] == b' ')
                && (index == bytes.len() || bytes[index] == b' ')
                && bytes[start..index].iter().all(u8::is_ascii_alphabetic)
            {
                if next_word_start == Some(start) {
                    // Replace the one unit already charged for the separator.
                    tokens -= 1;
                    start -= 1;
                }
                next_word_start = Some(index + 1);
            }
            tokens = tokens
                .checked_add(bytes[start..index].len().div_ceil(3) as u64)
                .ok_or_else(|| ContextBudgetError::Encoding("text estimate overflow".to_owned()))?;
        } else if byte.is_ascii_whitespace() {
            let start = index;
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            tokens = tokens
                .checked_add((index - start).div_ceil(4) as u64)
                .ok_or_else(|| ContextBudgetError::Encoding("text estimate overflow".to_owned()))?;
        } else if byte.is_ascii() {
            index += 1;
            tokens = tokens
                .checked_add(1)
                .ok_or_else(|| ContextBudgetError::Encoding("text estimate overflow".to_owned()))?;
        } else {
            let character = text[index..]
                .chars()
                .next()
                .expect("UTF-8 scalar at non-ASCII byte");
            let width = character.len_utf8();
            index += width;
            tokens = tokens
                .checked_add(width.div_ceil(2) as u64)
                .ok_or_else(|| ContextBudgetError::Encoding("text estimate overflow".to_owned()))?;
        }
    }
    Ok(Estimate {
        tokens,
        ..Estimate::default()
    })
}

fn opaque_estimate(text: &str) -> Estimate {
    let tokens = text.len().div_ceil(4) as u64;
    Estimate {
        tokens,
        opaque_proxy_tokens: tokens,
        image_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, AssistantContinuation, ContextCompiler, ContextLimitSource,
        MAX_CONTEXT_FRAGMENT_BYTES, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderModelIdentity, ProviderTransportOptionsFingerprint, SemanticLedgerEntry,
        ToolProposal,
    };
    use codepursuit_protocol::{AssistantItemId, ContextEpoch, ModelAttemptId, ToolCallId, TurnId};
    use serde_json::json;
    use std::sync::Arc;

    fn target(kind: &str) -> ProviderTargetV1 {
        target_with_surface(kind, "chat_completions")
    }

    fn target_with_surface(kind: &str, surface: &str) -> ProviderTargetV1 {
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

    fn user(turn: &str, text: &str) -> SemanticLedgerEntry {
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new(turn).unwrap(),
            source: codepursuit_core::TurnInputSource::User,
            input: text.to_owned(),
            attachments: Vec::new(),
        }
    }

    fn input_sample(budget: &ContextBudgetAssessment, actual: u64) -> ContextInputSample {
        let info = budget.request_estimate().unwrap();
        ContextInputSample {
            prefix: info.prefix.clone().unwrap(),
            request_bytes: info.request_bytes,
            local_tokens: info.local_tokens,
            input_tokens: actual,
        }
    }

    #[test]
    fn measured_input_replaces_only_identical_request_prefixes() {
        let chat = |target, tools, cap| {
            ProviderContextBudgetConsumer::chat(
                target,
                tools,
                true,
                vec![],
                NonZeroU32::new(cap),
                None,
            )
            .unwrap()
        };
        let endpoint = target("custom");
        let consumer = chat(endpoint.clone(), vec![], 512);
        let compiler = ContextCompiler::default();
        let mut ledger = vec![user("first", "检查金额和舍入规则")];
        let first = compiler.compile(ContextEpoch(0), &ledger).unwrap();
        let raw = consumer.assess(&first).unwrap();
        let sample = input_sample(&raw, 250);
        ledger.push(user("second", r#"{"amount":29,"discount":true}"#));
        let appended = compiler.compile(ContextEpoch(0), &ledger).unwrap();
        let next = consumer
            .assess_with_sample(&appended, Some(&sample))
            .unwrap();
        let local = consumer.assess(&appended).unwrap();
        let overflow = input_sample(&raw, u64::MAX);
        assert_eq!(
            consumer
                .assess_with_sample(&appended, Some(&overflow))
                .unwrap(),
            local
        );
        assert_eq!(
            next.estimated_tokens(),
            250 + local.estimated_tokens() - raw.estimated_tokens()
        );
        assert_eq!(
            next.estimate_source(),
            Some(ContextEstimateSource::ProviderInputPlusDelta)
        );
        assert_eq!(
            next.request_estimate().unwrap().measured_prefix_tokens,
            Some(250)
        );
        assert_eq!(
            next.request_estimate().unwrap().request_bytes,
            serde_json::to_vec(&consumer.payload(&appended).unwrap())
                .unwrap()
                .len()
        );
        let second = input_sample(&next, 272);
        ledger.push(user("third", "Summarize."));
        let third = compiler.compile(ContextEpoch(0), &ledger).unwrap();
        let calibrated = consumer.assess_with_sample(&third, Some(&second)).unwrap();
        assert_eq!(
            calibrated.estimated_tokens(),
            272 + consumer.assess(&third).unwrap().estimated_tokens() - local.estimated_tokens()
        );

        let check_reset = |budget: &ProviderContextBudgetConsumer, ctx: &CompiledContext| {
            assert_eq!(
                budget.assess_with_sample(ctx, Some(&second)).unwrap(),
                budget.assess(ctx).unwrap()
            );
        };
        check_reset(&consumer, &first);
        check_reset(
            &consumer,
            &compiler.compile(ContextEpoch(1), &ledger).unwrap(),
        );
        check_reset(&chat(endpoint.clone(), vec![], 513), &third);
        check_reset(
            &chat(
                endpoint.with_model(ProviderModelIdentity::new("new-model").unwrap()),
                vec![],
                512,
            ),
            &third,
        );
        let other = target("other").with_model(endpoint.model().clone());
        check_reset(&chat(other, vec![], 512), &third);
        let tool =
            ProviderToolDefinition::new("read", "Read a file", json!({"type":"object"})).unwrap();
        check_reset(&chat(endpoint, vec![tool], 512), &third);
        ledger[0] = user("first", "检查金额和退款规则");
        check_reset(
            &consumer,
            &compiler.compile(ContextEpoch(0), &ledger).unwrap(),
        );
    }

    #[test]
    fn same_prefix_calibration_changes_admission_without_changing_window_or_reserve() {
        let budget = |window| {
            let limits = ModelContextLimits::new(
                Some(window),
                None,
                None,
                ContextLimitSource::ExplicitConfiguration,
            )
            .unwrap();
            Arc::new(
                ProviderContextBudgetConsumer::chat(
                    target("custom"),
                    vec![],
                    true,
                    vec![],
                    NonZeroU32::new(4096),
                    Some(limits),
                )
                .unwrap(),
            )
        };
        let small = budget(32_768);
        let mut compiler = ContextCompiler::default().with_budget_consumer(small.clone());
        let mut ledger = vec![user("one", &"中".repeat(12_000))];
        let first = compiler.compile(ContextEpoch(0), &ledger).unwrap();
        let sample = input_sample(first.budget_assessment().unwrap(), 12_100);
        ledger.push(user("two", &"文".repeat(2000)));
        assert!(matches!(
            compiler.compile(ContextEpoch(0), &ledger),
            Err(codepursuit_core::ContextError::TokenBudgetExceeded { .. })
        ));
        let large = ContextCompiler::default()
            .with_budget_consumer(budget(1_000_000))
            .compile(ContextEpoch(0), &ledger)
            .unwrap();
        assert_eq!(
            large.budget_assessment().unwrap().input_ceiling(),
            Some(995_904)
        );
        compiler.set_input_sample(Some(sample));
        let admitted = compiler.compile(ContextEpoch(0), &ledger).unwrap();
        let info = admitted.budget_assessment().unwrap();
        assert_eq!(info.input_ceiling(), Some(28_672));
        assert_eq!(info.output_reserve(), Some(4096));
        assert_eq!(info.threshold(ContextBudgetMode::Normal), Some(25_805));
        assert_eq!(info.threshold(ContextBudgetMode::Summary), Some(28_672));
        let sparse_tsv = user("sparse", &"\t\t\t\t\t\t\t0\n".repeat(4096));
        assert!(matches!(
            compiler.compile(ContextEpoch(0), &[ledger[0].clone(), sparse_tsv]),
            Err(codepursuit_core::ContextError::TokenBudgetExceeded { required, .. }) if required > 28_672
        ));
        ledger.push(user("three", &"中".repeat(6000)));
        assert!(matches!(
            compiler.compile(ContextEpoch(0), &ledger),
            Err(codepursuit_core::ContextError::TokenBudgetExceeded { .. })
        ));
    }

    #[test]
    fn text_estimator_uses_the_documented_ascii_and_scalar_units() {
        assert_eq!(estimate_text("abc").unwrap().tokens, 1);
        assert_eq!(estimate_text("    ").unwrap().tokens, 1);
        assert_eq!(estimate_text("!").unwrap().tokens, 1);
        assert_eq!(estimate_text("中").unwrap().tokens, 2);
        assert_eq!(estimate_text("你好").unwrap().tokens, 4);
    }

    #[test]
    fn only_tool_prose_groups_single_spaces_with_plain_words() {
        let text = "Read all files";
        // "Read", " all" and " files" each take two three-byte units.
        assert_eq!(estimate_text(text).unwrap().tokens, 7);
        let description = json!({"description":text});
        for tool in [
            description.clone(),
            json!({"function":description}),
            json!({"functionDeclarations":[description]}),
        ] {
            let payload = json!({"tools":[tool]});
            assert_eq!(
                estimate_payload(&payload).unwrap().tokens + 1,
                estimate_value(&payload, EstimateScope::Generic)
                    .unwrap()
                    .tokens
            );
        }
        for value in [
            "Read  files",
            "Read\n  files",
            "Read\tfiles",
            "Read 42 files",
            "a1 b2",
            "file_name path.to.file",
            "Read 中文",
            "  Read",
            "Read ",
        ] {
            assert_eq!(
                estimate_string(value, true),
                estimate_text(value),
                "{value:?}"
            );
        }
        let content = json!({
            "tools":[{"parameters":{"description":text}}],
            "input":[{"type":"function_call_output","output":text},{"role":"user","content":text}]
        });
        assert_eq!(
            estimate_payload(&content).unwrap(),
            estimate_value(&content, EstimateScope::Generic).unwrap()
        );
    }

    #[test]
    fn options_are_excluded_but_tools_and_native_or_image_carriers_are_scoped() {
        let schema_signature = "s".repeat(80);
        let content = json!({
            "messages": [{"role":"user", "content": {
                "type":"reasoning", "signature": schema_signature
            }}],
            "tools": [{"type":"function", "function": {
                "name":"read", "parameters":{"type":"reasoning", "signature": "tool-signature"}
            }}]
        });
        let with_options = json!({
            "model":"ignored", "stream":true, "max_tokens":99999,
            "generationConfig":{"maxOutputTokens":99999},
            "reasoning_effort":"high",
            "messages": [{"role":"user", "content": {
                "type":"reasoning", "signature": "s".repeat(80)
            }}],
            "tools": [{"type":"function", "function": {
                "name":"read", "parameters":{"type":"reasoning", "signature": "tool-signature"}
            }}]
        });
        assert_eq!(
            estimate_payload(&content).unwrap(),
            estimate_payload(&with_options).unwrap()
        );
        assert_eq!(estimate_payload(&content).unwrap().opaque_proxy_tokens, 0);
        let user_data_url = json!({
            "messages": [{"role":"user", "content":{"url":"data:text/plain,".to_owned() + &"A".repeat(80)}}]
        });
        assert_eq!(estimate_payload(&user_data_url).unwrap().image_count, 0);
        let user_native_and_image_names = json!({
            "messages": [{"role":"user", "content": {
                "type":"object",
                "encrypted_content":"e".repeat(80),
                "signature":"s".repeat(80),
                "image_url":{"url":"data:image/png;base64,AAAA"}
            }}]
        });
        let ordinary = estimate_payload(&user_native_and_image_names).unwrap();
        assert_eq!(ordinary.opaque_proxy_tokens, 0);
        assert_eq!(ordinary.image_count, 0);

        let native = json!({
            "input": [{"type":"reasoning", "encrypted_content":"e".repeat(80)}]
        });
        let native_estimate = estimate_payload(&native).unwrap();
        assert!(native_estimate.opaque_proxy_tokens > 0);
        let secret = "z".repeat(80);
        let redacted = json!({
            "messages": [{"role":"assistant", "content":[{"type":"redacted_thinking","data":secret}]}]
        });
        let redacted_estimate = estimate_payload(&redacted).unwrap();
        assert_eq!(
            redacted_estimate.opaque_proxy_tokens,
            estimate_text(&secret).unwrap().tokens
        );
        let tool = json!({"tools":[{"parameters":{"type":"redacted_thinking","data":secret}}]});
        assert_eq!(estimate_payload(&tool).unwrap().opaque_proxy_tokens, 0);

        let deepseek_reasoning = json!({
            "messages": [{"role":"assistant", "reasoning_content":"r".repeat(80)}]
        });
        assert_eq!(
            estimate_payload(&deepseek_reasoning)
                .unwrap()
                .opaque_proxy_tokens,
            0
        );

        let image = json!({
            "messages": [{"role":"user", "content":[{
                "type":"image_url",
                "image_url":{"url":"data:image/png;base64,AAAA"}
            }]}]
        });
        assert_eq!(estimate_payload(&image).unwrap().image_count, 1);
        let responses_image = json!({
            "input": [{"role":"user", "content":[{
                "type":"input_image",
                "image_url":"data:image/png;base64,AAAA"
            }]}]
        });
        assert_eq!(estimate_payload(&responses_image).unwrap().image_count, 1);
        let gemini_signature = json!({
            "contents": [{"role":"model", "parts":[{
                "functionCall":{"name":"read", "args":{}},
                "thoughtSignature":"opaque"
            }]}]
        });
        assert!(
            estimate_payload(&gemini_signature)
                .unwrap()
                .opaque_proxy_tokens
                > 0
        );

        for image in [
            json!({
                "messages": [{"role":"user", "content":[{
                    "type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"A"}
                }]}]
            }),
            json!({
                "contents": [{"role":"user", "parts":[{
                    "inlineData":{"mimeType":"image/png", "data":"A"}
                }]}]
            }),
        ] {
            let longer = if image["messages"].is_array() {
                json!({
                    "messages": [{"role":"user", "content":[{
                        "type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"A".repeat(1000)}
                    }]}]
                })
            } else {
                json!({
                    "contents": [{"role":"user", "parts":[{
                        "inlineData":{"mimeType":"image/png", "data":"A".repeat(1000)}
                    }]}]
                })
            };
            assert_eq!(
                estimate_payload(&image).unwrap().tokens,
                estimate_payload(&longer).unwrap().tokens
            );
            assert_eq!(estimate_payload(&longer).unwrap().image_count, 1);
        }
    }

    #[test]
    fn native_tool_result_images_are_unestimated_without_recursing_into_user_json() {
        let carriers: [fn(String) -> Value; 3] = [
            |data: String| {
                json!({
                    "input":[{"type":"function_call_output", "call_id":"call-1", "output":[
                        {"type":"input_text", "text":"captured"},
                        {"type":"input_image", "image_url":format!("data:image/png;base64,{data}")}
                    ]}]
                })
            },
            |data: String| {
                json!({
                    "messages":[{"role":"user", "content":[{"type":"tool_result", "tool_use_id":"call-1",
                        "content":[{"type":"text", "text":"captured"},
                            {"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":data}}
                        ]
                    }]}]
                })
            },
            |data: String| {
                json!({
                    "contents":[{"role":"user", "parts":[{"functionResponse":{
                        "id":"call-1", "name":"preview", "response":{"outcome":{"ok":true}},
                        "parts":[{"inlineData":{"mimeType":"image/png", "data":data, "displayName":"preview image"}}]
                    }}]}]
                })
            },
        ];

        for build in carriers {
            let short = estimate_payload(&build("A".to_owned())).unwrap();
            let long = estimate_payload(&build("A".repeat(2048))).unwrap();
            assert_eq!(short.image_count, 1);
            assert_eq!(long.image_count, 1);
            assert_eq!(short.tokens, long.tokens);
        }

        let generic_short = estimate_value(
            &json!({"type":"tool_result", "content":[{"type":"image", "source":{"data":"A"}}]}),
            EstimateScope::Generic,
        )
        .unwrap();
        let generic_long = estimate_value(
            &json!({"type":"tool_result", "content":[{"type":"image", "source":{"data":"A".repeat(2048)}}]}),
            EstimateScope::Generic,
        )
        .unwrap();
        assert_eq!(generic_long.image_count, 0);
        assert!(generic_long.tokens > generic_short.tokens);
    }

    #[test]
    fn kimi_plaintext_reasoning_is_counted_once_by_the_real_request_consumer() {
        let turn_id = TurnId::new("kimi-budget-turn").unwrap();
        let attempt_id = ModelAttemptId::new("kimi-budget-attempt").unwrap();
        let without_reasoning = ContextCompiler::default()
            .compile(
                ContextEpoch(0),
                &[
                    user("kimi-budget-turn", "continue the work"),
                    SemanticLedgerEntry::FinalAssistantItemCommitted {
                        turn_id: turn_id.clone(),
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: AssistantItemId::new("kimi-budget-assistant").unwrap(),
                        text: "visible reply".to_owned(),
                        continuation: None,
                    },
                ],
            )
            .unwrap();
        let kimi = target("kimi");
        let with_reasoning = ContextCompiler::default()
            .compile(
                ContextEpoch(0),
                &[
                    user("kimi-budget-turn", "continue the work"),
                    SemanticLedgerEntry::FinalAssistantItemCommitted {
                        turn_id,
                        attempt_id,
                        assistant_item_id: AssistantItemId::new("kimi-budget-assistant").unwrap(),
                        text: "visible reply".to_owned(),
                        continuation: Some(
                            AssistantContinuation::new("r".repeat(80))
                                .with_origin(kimi.connection_digest(), kimi.model().clone()),
                        ),
                    },
                ],
            )
            .unwrap();
        let budget = |model| {
            ProviderContextBudgetConsumer::chat(model, Vec::new(), true, Vec::new(), None, None)
                .unwrap()
        };
        let consumer = budget(kimi.clone());
        let plain = consumer
            .assess(&without_reasoning)
            .unwrap()
            .estimated_tokens();
        let native = consumer.assess(&with_reasoning).unwrap().estimated_tokens();
        assert!(native > plain);
        assert_eq!(
            native - plain,
            estimate_text(&"r".repeat(80)).unwrap().tokens
        );
        let other = budget(kimi.with_model(ProviderModelIdentity::new("kimi-other").unwrap()));
        assert_eq!(
            other.assess(&with_reasoning).unwrap().estimated_tokens(),
            other.assess(&without_reasoning).unwrap().estimated_tokens(),
        );
    }

    #[test]
    fn known_input_limit_allows_a_real_request_above_the_byte_fallback() {
        let limits = ModelContextLimits::new(
            Some(1_000_000),
            Some(1_000_000),
            Some(100_000),
            ContextLimitSource::DirectoryObservation,
        )
        .unwrap();
        let consumer = ProviderContextBudgetConsumer::chat(
            target("deepseek"),
            Vec::new(),
            false,
            Vec::new(),
            NonZeroU32::new(64_000),
            Some(limits),
        )
        .unwrap();
        let ledger = (0..5)
            .map(|index| {
                user(
                    &format!("turn-{index}"),
                    &"x".repeat(MAX_CONTEXT_FRAGMENT_BYTES),
                )
            })
            .collect::<Vec<_>>();
        let compiled = ContextCompiler::default()
            .with_budget_consumer(Arc::new(consumer))
            .compile(ContextEpoch(0), &ledger)
            .unwrap();
        assert!(compiled.total_bytes() > codepursuit_core::DEFAULT_CONTEXT_BUDGET_BYTES);
        let assessment = compiled.budget_assessment().unwrap();
        assert_eq!(
            assessment.estimate_source(),
            Some(ContextEstimateSource::LocalRequestHeuristic)
        );
        assert_eq!(assessment.output_reserve(), Some(64_000));
        assert_eq!(
            assessment.reserve_source(),
            ContextReserveSource::RequestCap
        );
        assert_eq!(assessment.input_ceiling(), Some(936_000));
    }

    #[test]
    fn unknown_limits_keep_the_byte_fallback() {
        let consumer = ProviderContextBudgetConsumer::chat(
            target("custom"),
            Vec::new(),
            false,
            Vec::new(),
            None,
            None,
        )
        .unwrap();
        let ledger = (0..5)
            .map(|index| {
                user(
                    &format!("unknown-{index}"),
                    &"x".repeat(MAX_CONTEXT_FRAGMENT_BYTES),
                )
            })
            .collect::<Vec<_>>();
        let error = ContextCompiler::default()
            .with_budget_consumer(Arc::new(consumer))
            .compile(ContextEpoch(0), &ledger)
            .unwrap_err();
        assert!(matches!(
            error,
            codepursuit_core::ContextError::BudgetExceeded {
                available: codepursuit_core::DEFAULT_CONTEXT_BUDGET_BYTES,
                ..
            }
        ));
    }

    #[test]
    fn unknown_limits_still_report_the_request_output_reserve() {
        let adapter = crate::ChatCompletionsAdapter::new(
            target("deepseek"),
            crate::ChatCompletionsDialect::DeepSeek,
        )
        .unwrap();
        let consumer =
            crate::NativeProviderAdapter::context_budget_consumer(&adapter, None, None).unwrap();
        let context = ContextCompiler::default()
            .compile(ContextEpoch(0), &[])
            .unwrap();

        let assessment = consumer.assess(&context).unwrap();
        assert_eq!(
            assessment.estimate_source(),
            Some(ContextEstimateSource::LocalRequestHeuristic)
        );
        assert_eq!(assessment.estimated_tokens(), 9);
        assert_eq!(assessment.input_ceiling(), None);
        assert_eq!(assessment.output_reserve(), Some(32_000));
        assert_eq!(
            assessment.reserve_source(),
            ContextReserveSource::RequestCap
        );
    }

    #[test]
    fn budget_payload_builders_include_configured_effort() {
        let effort = NativeReasoningEffort::new("future-level").unwrap();
        let context = ContextCompiler::default()
            .compile(ContextEpoch(0), &[])
            .unwrap();

        use crate::NativeProviderAdapter;
        use crate::request::sealed::NativeProviderRequestEncoder;
        let anthropic_target = target_with_surface("anthropic", "messages");
        let mut adapter = AnthropicMessagesAdapter::new(anthropic_target.clone()).unwrap();
        adapter
            .select_model(
                anthropic_target.model().clone(),
                Some(effort.clone()),
                None,
                None,
            )
            .unwrap();
        adapter
            .set_anthropic_speed(Some(codepursuit_core::ProviderSpeed::new("fast").unwrap()))
            .unwrap();
        let anthropic = ProviderContextBudgetConsumer::anthropic(adapter, None, None).unwrap();
        assert_eq!(
            anthropic.payload(&context).unwrap()["output_config"]["effort"],
            "future-level"
        );
        assert_eq!(anthropic.payload(&context).unwrap()["speed"], "fast");

        for kind in ["kimi", "zai"] {
            let chat = ProviderContextBudgetConsumer::chat(
                target(kind),
                Vec::new(),
                kind == "kimi",
                vec![("reasoning_effort", json!(effort.as_str()))],
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                chat.payload(&context).unwrap()["reasoning_effort"],
                "future-level",
                "{kind}"
            );
        }
    }

    fn gemini_request_with_tool_argument(data: &str) -> Value {
        let turn_id = TurnId::new("budget-tool-turn").unwrap();
        let tool_call_id = ToolCallId::new("budget-tool-call").unwrap();
        let proposal = ToolProposal::new(
            tool_call_id.clone(),
            "read_file",
            serde_json::to_string(&json!({
                "inlineData": {"mimeType":"image/png", "data":data}
            }))
            .unwrap(),
        )
        .unwrap();
        let context = ContextCompiler::default()
            .compile(
                ContextEpoch(0),
                &[
                    user("budget-tool-turn", "inspect the file"),
                    SemanticLedgerEntry::ToolProposalRejected {
                        turn_id,
                        attempt_id: codepursuit_protocol::ModelAttemptId::new(
                            "budget-tool-attempt",
                        )
                        .unwrap(),
                        tool_call_id,
                        proposal,
                        message: "rejected for the estimator fixture".to_owned(),
                    },
                ],
            )
            .unwrap();
        gemini_value(&target("gemini"), &[], &context, None, None).unwrap()
    }

    #[test]
    fn ordinary_gemini_tool_args_are_counted_at_their_real_encoder_position() {
        let short = gemini_request_with_tool_argument("A");
        let long = gemini_request_with_tool_argument(&"A".repeat(9_000));
        let short_estimate = estimate_payload(&short).unwrap();
        let long_estimate = estimate_payload(&long).unwrap();

        assert_eq!(short_estimate.image_count, 0);
        assert_eq!(long_estimate.image_count, 0);
        assert!(long_estimate.tokens > short_estimate.tokens);
    }

    #[test]
    fn non_positive_total_reserve_is_rejected_before_context_compilation() {
        let limits = ModelContextLimits::new(
            Some(16_000),
            None,
            Some(16_000),
            ContextLimitSource::DirectoryObservation,
        )
        .unwrap();
        let error = ProviderContextBudgetConsumer::chat(
            target("deepseek"),
            Vec::new(),
            false,
            Vec::new(),
            NonZeroU32::new(16_000),
            Some(limits),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ContextBudgetError::InvalidConfiguration(detail)
                if detail.contains("does not leave room")
        ));
    }

    #[test]
    fn actual_output_cap_changes_the_effective_input_ceiling() {
        let limits = ModelContextLimits::new(
            Some(1_000),
            None,
            Some(400),
            ContextLimitSource::DirectoryObservation,
        )
        .unwrap();
        let explicit = ProviderContextBudgetConsumer::chat(
            target("custom"),
            Vec::new(),
            false,
            Vec::new(),
            NonZeroU32::new(200),
            Some(limits.clone()),
        )
        .unwrap();
        let conservative = ProviderContextBudgetConsumer::chat(
            target("custom"),
            Vec::new(),
            false,
            Vec::new(),
            None,
            Some(limits),
        )
        .unwrap();
        let context = ContextCompiler::default()
            .compile(ContextEpoch(0), &[])
            .unwrap();
        assert_eq!(
            explicit.assess(&context).unwrap().input_ceiling(),
            Some(800)
        );
        assert_eq!(
            conservative.assess(&context).unwrap().input_ceiling(),
            Some(600)
        );
    }

    #[test]
    fn known_input_overage_is_rejected_as_tokens_before_a_request_attempt() {
        let limits = ModelContextLimits::new(
            Some(1_000),
            Some(1_000),
            Some(100),
            ContextLimitSource::ExplicitConfiguration,
        )
        .unwrap();
        let consumer = ProviderContextBudgetConsumer::chat(
            target("custom"),
            Vec::new(),
            false,
            Vec::new(),
            NonZeroU32::new(100),
            Some(limits),
        )
        .unwrap();
        let error = ContextCompiler::default()
            .with_budget_consumer(Arc::new(consumer))
            .compile(
                ContextEpoch(0),
                &[user("over-limit", &"x".repeat(64 * 1024))],
            )
            .unwrap_err();
        assert!(matches!(
            error,
            codepursuit_core::ContextError::TokenBudgetExceeded { .. }
        ));
    }
}
