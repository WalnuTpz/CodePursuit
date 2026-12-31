use crate::ProviderAdapterError;
use crate::gemini_parts::{ReplayCall, decode_continuation};
use crate::openai_parts::{
    decode_continuation as decode_openai_continuation, output_to_input_item,
};
use crate::{AnthropicThinking, GeminiThinking};
use base64::Engine as _;
use codepursuit_core::{
    AssistantContinuation, CompiledContext, ContextAttachment, ContextBudgetMode,
    ContextFragmentContent, ContextFragmentKind, MAX_TOOL_NAME_BYTES, ProviderRequest,
    ProviderServiceTier, ProviderSpeed, ProviderTargetV1,
};
use codepursuit_protocol::CanonicalToolOutcome;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;

/// Only DeepSeek Chat accepts its textual reasoning on another model of the
/// same connection. Other model changes use visible messages and Tool history.
pub fn permits_native_replay(
    target: &ProviderTargetV1,
    continuation: &AssistantContinuation,
) -> Result<bool, ProviderAdapterError> {
    let (connection, model) = continuation.origin().ok_or_else(|| {
        ProviderAdapterError::new(
            "Private history has no source binding. Start a new Session to continue.",
        )
    })?;
    if *connection != target.connection_digest() {
        return Err(ProviderAdapterError::new(
            "Private history belongs to another Provider connection. Reopen with the original connection or start a new Session.",
        ));
    }
    Ok(
        (model == target.model() && crate::common::documented_snapshot(target).is_none())
            || (target.provider_kind().as_str() == "deepseek"
                && target.api_surface().name() == "chat_completions"),
    )
}

// A previous alias resolution cannot authorize replay to a future snapshot.
// The public Tool exchange remains usable without model-bound private state.
fn require_snapshot_for_private_state(
    target: &ProviderTargetV1,
    continuation: &AssistantContinuation,
) -> Result<(), ProviderAdapterError> {
    if let Some(snapshot) = crate::common::documented_snapshot(target)
        && continuation
            .origin()
            .is_some_and(|(_, model)| model.as_str() == snapshot || model == target.model())
    {
        return Err(ProviderAdapterError::new(
            "Private history requires the exact model version. Choose the reported version with /model before continuing. Saved Tool results are preserved.",
        ));
    }
    Ok(())
}

pub(crate) const CODING_OUTPUT_TOKENS: NonZeroU32 = NonZeroU32::new(32_000).unwrap();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderToolDefinition {
    name: String,
    description: String,
    input_schema: Value,
}

impl ProviderToolDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Result<Self, ProviderAdapterError> {
        let name = name.into();
        if name.trim().is_empty() || !input_schema.is_object() {
            return Err(ProviderAdapterError::new(
                "Provider Tool requires a name and object input schema",
            ));
        }
        if name.len() > MAX_TOOL_NAME_BYTES {
            return Err(ProviderAdapterError::new(
                "Provider Tool name exceeds the Runtime name limit",
            ));
        }
        Ok(Self {
            name,
            description: description.into(),
            input_schema,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn input_schema(&self) -> &Value {
        &self.input_schema
    }
}

const PORTABLE_TOOL_NAME_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderToolNameMap {
    canonical_to_wire: HashMap<String, String>,
    wire_to_canonical: HashMap<String, String>,
}

impl ProviderToolNameMap {
    pub(crate) fn new(tools: &[ProviderToolDefinition]) -> Result<Self, ProviderAdapterError> {
        let mut names = Self {
            canonical_to_wire: HashMap::with_capacity(tools.len()),
            wire_to_canonical: HashMap::with_capacity(tools.len()),
        };
        // Literal names have priority over short aliases such as workspace.read.
        for literal in [true, false] {
            for tool in tools {
                if provider_tool_name_is_wire_safe(tool.name()) == literal {
                    names.insert(tool.name())?;
                }
            }
        }
        Ok(names)
    }

    fn insert(&mut self, canonical: &str) -> Result<(), ProviderAdapterError> {
        if self.canonical_to_wire.contains_key(canonical) {
            return Err(ProviderAdapterError::new(
                "Provider Tool names must be unique",
            ));
        }
        let wire = provider_tool_wire_name(canonical, &self.wire_to_canonical);
        if self
            .wire_to_canonical
            .insert(wire.clone(), canonical.to_owned())
            .is_some()
        {
            return Err(ProviderAdapterError::new(
                "Provider Tool wire names collide",
            ));
        }
        self.canonical_to_wire.insert(canonical.to_owned(), wire);
        Ok(())
    }

    pub(crate) fn wire_name(&self, canonical_name: &str) -> &str {
        self.canonical_to_wire
            .get(canonical_name)
            .map(String::as_str)
            .expect("declared tools have a wire name")
    }

    fn historical_name<'a>(&'a self, operation: &'a str) -> &'a str {
        // An undeclared call is recorded and rejected under its original wire
        // name. It has no binding to add to the current request's decoder.
        self.canonical_to_wire
            .get(operation)
            .map(String::as_str)
            .unwrap_or(operation)
    }

    pub(crate) fn canonical_name<'a>(&'a self, wire_name: &'a str) -> &'a str {
        self.wire_to_canonical
            .get(wire_name)
            .map(String::as_str)
            .unwrap_or(wire_name)
    }

    pub(crate) fn canonical_to_wire(&self) -> &HashMap<String, String> {
        &self.canonical_to_wire
    }

    pub(crate) fn from_canonical_to_wire(canonical_to_wire: HashMap<String, String>) -> Self {
        let wire_to_canonical = canonical_to_wire
            .iter()
            .map(|(canonical, wire)| (wire.clone(), canonical.clone()))
            .collect();
        Self {
            canonical_to_wire,
            wire_to_canonical,
        }
    }

    pub(crate) fn for_request(
        tools: &[ProviderToolDefinition],
        request: &ProviderRequest,
    ) -> Result<Self, ProviderAdapterError> {
        Self::for_context(tools, request_context(request)?)
    }

    pub(crate) fn for_context(
        tools: &[ProviderToolDefinition],
        context: &CompiledContext,
    ) -> Result<Self, ProviderAdapterError> {
        let mut names = Self::new(tools)?;
        // History participates in decoding, never in the advertised Tool list.
        for fragment in context.fragments() {
            if let ContextFragmentContent::ToolCall { operation, .. } = fragment.content()
                && !provider_tool_name_is_wire_safe(operation)
                && !names.canonical_to_wire.contains_key(operation)
            {
                names.insert(operation)?;
            }
        }
        Ok(names)
    }
}

pub(crate) fn provider_tool_name_is_wire_safe(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= PORTABLE_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn provider_tool_wire_name(canonical: &str, used: &HashMap<String, String>) -> String {
    let mut stem = canonical
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') {
                char::from(byte)
            } else {
                '_'
            }
        })
        .collect::<String>();
    // MCP server IDs cannot contain underscores. Keep the two components
    // readable when the native function name needs no escaping. Reserve this
    // namespace so e.g. mcp.result.read cannot alias the local mcp_result.read.
    if let Some((server, function)) = canonical
        .strip_prefix("mcp.")
        .and_then(|name| name.split_once('.'))
    {
        let qualified = format!("mcp__{server}__{function}");
        if !server.contains('_')
            && provider_tool_name_is_wire_safe(&qualified)
            && !qualified.contains("__cp_")
        {
            return qualified;
        }
    } else if !stem.starts_with("mcp__")
        && !stem.contains("__cp_")
        && stem.len() <= PORTABLE_TOOL_NAME_BYTES
        && !used.contains_key(&stem)
    {
        return stem;
    }
    // Hash the full identity (including the server) before truncation, even
    // when this is currently the only Tool with this stem.
    let digest = Sha256::digest(canonical.as_bytes());
    let suffix = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&digest[..16]);
    stem.truncate(PORTABLE_TOOL_NAME_BYTES - "__cp_".len() - suffix.len());
    format!("{stem}__cp_{suffix}")
}

pub(crate) mod sealed {
    use crate::AnthropicThinking;
    use crate::GeminiThinking;
    use crate::ProviderAdapterError;
    use crate::request::ProviderToolNameMap;
    use codepursuit_core::{ProviderRequest, ProviderTargetV1};
    use serde_json::Value;
    use std::fmt;

    #[derive(Clone, PartialEq, Eq)]
    pub struct EncodedProviderRequest {
        body: Vec<u8>,
        gemini_tool_names: Option<ProviderToolNameMap>,
        target: ProviderTargetV1,
    }

    impl fmt::Debug for EncodedProviderRequest {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("EncodedProviderRequest")
                .field("bytes", &self.body.len())
                .finish()
        }
    }

    impl EncodedProviderRequest {
        pub(super) fn json(
            target: &ProviderTargetV1,
            value: &Value,
        ) -> Result<Self, ProviderAdapterError> {
            serde_json::to_vec(value)
                .map(|body| Self {
                    body,
                    gemini_tool_names: None,
                    target: target.clone(),
                })
                .map_err(|_| ProviderAdapterError::new("Provider request JSON encoding failed"))
        }

        pub(super) fn gemini(
            target: &ProviderTargetV1,
            value: &Value,
            tool_names: ProviderToolNameMap,
        ) -> Result<Self, ProviderAdapterError> {
            let mut encoded = Self::json(target, value)?;
            encoded.gemini_tool_names = Some(tool_names);
            Ok(encoded)
        }

        pub(crate) fn gemini_continuation(
            body: Vec<u8>,
            tool_names: ProviderToolNameMap,
            target: ProviderTargetV1,
        ) -> Self {
            Self {
                body,
                gemini_tool_names: Some(tool_names),
                target,
            }
        }

        pub(crate) fn body(&self) -> &[u8] {
            &self.body
        }

        /// Inspect the adapter-bound replay payload without exposing its private data.
        pub fn carries_native_probe_state(&self) -> bool {
            fn present(value: &Value) -> bool {
                value.as_str().is_some_and(|text| !text.trim().is_empty())
            }
            fn entries(value: &Value) -> impl Iterator<Item = &Value> {
                value.as_array().into_iter().flatten()
            }
            let Ok(body) = serde_json::from_slice::<Value>(&self.body) else {
                return false;
            };
            match self.target.api_surface().name() {
                "generate_content" => {
                    present(&body["continuationToken"])
                        || entries(&body["contents"]).any(|content| {
                            content["role"] == "model"
                                && entries(&content["parts"]).any(|part| {
                                    present(&part["thoughtSignature"])
                                        && (part["text"].is_string()
                                            || part["functionCall"].is_object())
                                })
                        })
                }
                "responses" => entries(&body["input"]).any(|item| {
                    item["type"] == "reasoning"
                        && match self.target.provider_kind().as_str() {
                            "deepseek" => entries(&item["content"]).any(|part| {
                                part["type"] == "reasoning_text" && present(&part["text"])
                            }),
                            "openai" => present(&item["encrypted_content"]),
                            _ => false,
                        }
                }),
                "messages" => entries(&body["messages"]).any(|message| {
                    message["role"] == "assistant"
                        && entries(&message["content"]).any(|block| match block["type"].as_str() {
                            Some("thinking") => present(&block["signature"]),
                            Some("redacted_thinking") => present(&block["data"]),
                            _ => false,
                        })
                }),
                "chat_completions" => entries(&body["messages"]).any(|message| {
                    message["role"] == "assistant"
                        && (present(&message["reasoning_content"])
                            || present(&message["reasoning"]))
                }),
                _ => false,
            }
        }

        /// Observe the encoded payload in cross-crate integration tests.
        #[cfg(feature = "test-support")]
        #[doc(hidden)]
        pub fn test_body(&self) -> &[u8] {
            &self.body
        }

        pub(crate) fn gemini_tool_names(&self) -> Option<&ProviderToolNameMap> {
            self.gemini_tool_names.as_ref()
        }

        pub(crate) fn require_target(
            &self,
            target: &ProviderTargetV1,
        ) -> Result<(), ProviderAdapterError> {
            if &self.target != target {
                return Err(ProviderAdapterError::new(
                    "Encoded request and dispatch use different Provider targets",
                ));
            }
            Ok(())
        }
    }

    pub trait NativeProviderRequestEncoder: Send {
        fn select_model(
            &mut self,
            model: codepursuit_core::ProviderModelIdentity,
            effort: Option<crate::NativeReasoningEffort>,
            anthropic_thinking: Option<AnthropicThinking>,
            gemini_thinking: Option<GeminiThinking>,
        ) -> Result<(), ProviderAdapterError>;

        fn encode_request(
            &self,
            request: &ProviderRequest,
            max_output_tokens: Option<std::num::NonZeroU32>,
        ) -> Result<EncodedProviderRequest, ProviderAdapterError>;
    }
}

pub use sealed::EncodedProviderRequest;

pub(crate) fn encode_json_request(
    target: &ProviderTargetV1,
    value: &Value,
) -> Result<EncodedProviderRequest, ProviderAdapterError> {
    EncodedProviderRequest::json(target, value)
}

pub(crate) fn request_context(
    request: &ProviderRequest,
) -> Result<&CompiledContext, ProviderAdapterError> {
    match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            Ok(context)
        }
        ProviderRequest::NativeContinuation { .. } => Err(ProviderAdapterError::new(
            "native continuation is unsupported by this Provider adapter",
        )),
    }
}

struct OpenAiReplayState {
    message_texts: HashMap<String, String>,
    function_calls: HashMap<String, (String, String)>,
    matched_messages: HashSet<String>,
    matched_function_calls: HashSet<String>,
    emitted_outcomes: HashSet<String>,
}

fn attachment_description(attachment: &ContextAttachment) -> String {
    if attachment.media_type() == "text/plain" {
        let text = std::str::from_utf8(attachment.bytes())
            .expect("Core resolves text attachments as UTF-8");
        format!(
            "[Attached text file: {}]\n{text}",
            attachment.display_name()
        )
    } else {
        format!("[Attached image: {}]", attachment.display_name())
    }
}

fn attachment_base64(attachment: &ContextAttachment) -> String {
    base64::engine::general_purpose::STANDARD.encode(attachment.bytes())
}

fn anthropic_result_content(outcome: &str, attachments: &[ContextAttachment]) -> Value {
    if attachments.is_empty() {
        return Value::String(outcome.to_owned());
    }
    let mut parts = vec![json!({"type":"text", "text":outcome})];
    for attachment in attachments {
        parts.push(json!({
            "type":"text",
            "text":attachment_description(attachment),
        }));
        if attachment.media_type() != "text/plain" {
            parts.push(json!({
                "type":"image",
                "source":{
                    "type":"base64",
                    "media_type":attachment.media_type(),
                    "data":attachment_base64(attachment),
                },
            }));
        }
    }
    Value::Array(parts)
}

pub(crate) fn encode_chat_completions_request(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    request: &ProviderRequest,
    max_output_tokens: Option<NonZeroU32>,
    include_usage: bool,
    extra: impl IntoIterator<Item = (&'static str, Value)>,
) -> Result<EncodedProviderRequest, ProviderAdapterError> {
    let value = chat_completions_value(
        target,
        tools,
        request_context(request)?,
        max_output_tokens,
        include_usage,
        extra,
    )?;
    encode_json_request(target, &value)
}

pub(crate) fn chat_completions_value(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    context: &CompiledContext,
    max_output_tokens: Option<NonZeroU32>,
    include_usage: bool,
    extra: impl IntoIterator<Item = (&'static str, Value)>,
) -> Result<Value, ProviderAdapterError> {
    if context.fragments().iter().any(|fragment| {
        matches!(
            fragment.content(),
            ContextFragmentContent::ToolOutcome { attachments, .. } if !attachments.is_empty()
        )
    }) {
        return Err(ProviderAdapterError::new(
            "Chat Completions tool messages cannot carry images",
        ));
    }
    let tool_names = ProviderToolNameMap::for_context(tools, context)?;
    let mut body = serde_json::Map::new();
    body.insert(
        "model".to_owned(),
        Value::String(target.model().as_str().to_owned()),
    );
    body.insert("stream".to_owned(), Value::Bool(true));
    if let Some(limit) = max_output_tokens {
        body.insert("max_tokens".to_owned(), json!(limit));
    }
    if include_usage {
        body.insert("stream_options".to_owned(), json!({"include_usage": true}));
    }
    body.insert(
        "messages".to_owned(),
        Value::Array(chat_messages(
            target,
            context,
            &tool_names,
            match (target.provider_kind().as_str(), target.api_surface().name()) {
                ("deepseek" | "kimi" | "zai", "chat_completions") => {
                    Some(ChatContinuationField::ReasoningContent)
                }
                ("custom", "chat_completions") => Some(ChatContinuationField::Reasoning),
                _ => None,
            },
        )?),
    );
    if context.budget_mode() == ContextBudgetMode::Normal && !tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(
                tools
                    .iter()
                    .map(|tool| {
                        let wire_name = tool_names.wire_name(tool.name());
                        json!({
                            "type": "function",
                            "function": {
                                "name": wire_name,
                                "description": tool.description(),
                                "parameters": tool.input_schema(),
                            }
                        })
                    })
                    .collect(),
            ),
        );
        body.insert("tool_choice".to_owned(), Value::String("auto".to_owned()));
    }
    for (key, value) in extra {
        body.insert(key.to_owned(), value);
    }
    Ok(Value::Object(body))
}

pub(crate) fn encode_openai_responses_request(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    request: &ProviderRequest,
    max_output_tokens: Option<NonZeroU32>,
    reasoning_effort: Option<&crate::NativeReasoningEffort>,
    service_tier: Option<&ProviderServiceTier>,
) -> Result<EncodedProviderRequest, ProviderAdapterError> {
    let value = openai_responses_value(
        target,
        tools,
        request_context(request)?,
        max_output_tokens,
        reasoning_effort,
        service_tier,
    )?;
    encode_json_request(target, &value)
}

pub(crate) fn openai_responses_value(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    context: &CompiledContext,
    max_output_tokens: Option<NonZeroU32>,
    reasoning_effort: Option<&crate::NativeReasoningEffort>,
    service_tier: Option<&ProviderServiceTier>,
) -> Result<Value, ProviderAdapterError> {
    let fragments = context.fragments();
    let deepseek_responses =
        target.provider_kind().as_str() == "deepseek" && target.api_surface().name() == "responses";
    if deepseek_responses
        && target.model().as_str() != "deepseek-flash"
        && fragments.iter().any(|fragment| match fragment.content() {
            ContextFragmentContent::UserInput { attachments, .. }
            | ContextFragmentContent::ToolOutcome { attachments, .. } => attachments
                .iter()
                .any(|attachment| attachment.media_type().starts_with("image/")),
            _ => false,
        })
    {
        return Err(ProviderAdapterError::new(
            "DeepSeek Responses image input requires the deepseek-flash model",
        ));
    }
    let tool_names = ProviderToolNameMap::for_context(tools, context)?;
    let mut input = Vec::new();
    let mut replays = HashMap::<String, OpenAiReplayState>::new();
    for fragment in fragments {
        match (fragment.kind(), fragment.content()) {
            (
                ContextFragmentKind::AgentInstruction
                | ContextFragmentKind::ProjectInstruction
                | ContextFragmentKind::PersonalInstruction,
                ContextFragmentContent::Text(text),
            ) => input.push(json!({
                "role": if deepseek_responses { "system" } else { "developer" },
                "content": text,
            })),
            (
                ContextFragmentKind::Summary
                | ContextFragmentKind::UserInput
                | ContextFragmentKind::LocalAction,
                ContextFragmentContent::Text(text),
            ) => input.push(json!({"role": "user", "content": text})),
            (
                ContextFragmentKind::AssistantText,
                ContextFragmentContent::AssistantMessage {
                    attempt_id,
                    assistant_item_id,
                    text,
                    continuation,
                    ..
                },
            ) => {
                if let Some(continuation) = continuation {
                    let native = permits_native_replay(target, continuation)?;
                    let decoded = decode_openai_continuation(continuation.as_str())?;
                    if !native
                        && decoded
                            .output
                            .iter()
                            .any(|item| item["type"] == "reasoning")
                    {
                        require_snapshot_for_private_state(target, continuation)?;
                    }
                    if decoded.attempt_id != attempt_id.as_str()
                        || decoded.assistant_item_id != assistant_item_id.as_str()
                    {
                        return Err(ProviderAdapterError::new(
                            "OpenAI native continuation identity does not match its assistant item",
                        ));
                    }
                    if decoded.messages.first().is_some_and(|message| {
                        message.assistant_item_id != assistant_item_id.as_str()
                    }) {
                        return Err(ProviderAdapterError::new(
                            "OpenAI native continuation is not attached to its first message",
                        ));
                    }
                    let mut message_texts = HashMap::new();
                    for message in &decoded.messages {
                        if message_texts
                            .insert(message.assistant_item_id.clone(), message.text.clone())
                            .is_some()
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI native continuation repeats an assistant item",
                            ));
                        }
                    }
                    let mut function_calls = HashMap::new();
                    for call in &decoded.function_calls {
                        if function_calls
                            .insert(
                                call.call_id.clone(),
                                (call.name.clone(), call.arguments.clone()),
                            )
                            .is_some()
                        {
                            return Err(ProviderAdapterError::new(
                                "OpenAI native continuation repeats a function call",
                            ));
                        }
                    }
                    if replays.contains_key(&decoded.attempt_id) {
                        return Err(ProviderAdapterError::new(
                            "OpenAI native continuation is duplicated for an attempt",
                        ));
                    }
                    for output in &decoded.output {
                        if native {
                            input.push(if deepseek_responses {
                                deepseek_responses_input_item(output)
                            } else {
                                output_to_input_item(output)
                            });
                        } else {
                            // The ledger may interleave outcomes with calls. Emit the
                            // validated public items in the original response order.
                            match output["type"].as_str() {
                                Some("message") => {
                                    let id =
                                        output["id"].as_str().expect("decoded message has an ID");
                                    input.push(
                                        json!({"role":"assistant","content":message_texts[id]}),
                                    );
                                }
                                Some("function_call") => input.push(json!({
                                    "type":"function_call", "call_id":output["call_id"],
                                    "name":output["name"], "arguments":output["arguments"],
                                })),
                                _ => {}
                            }
                        }
                    }
                    let mut state = OpenAiReplayState {
                        message_texts,
                        function_calls,
                        matched_messages: HashSet::new(),
                        matched_function_calls: HashSet::new(),
                        emitted_outcomes: HashSet::new(),
                    };
                    match state.message_texts.get(assistant_item_id.as_str()) {
                        Some(expected) if expected == text => {
                            state
                                .matched_messages
                                .insert(assistant_item_id.as_str().to_owned());
                        }
                        Some(_) => {
                            return Err(ProviderAdapterError::new(
                                "OpenAI native message text does not match canonical text",
                            ));
                        }
                        None if !state.message_texts.is_empty() => {
                            return Err(ProviderAdapterError::new(
                                "OpenAI native continuation carrier item is not a message",
                            ));
                        }
                        None if !text.is_empty() => {
                            return Err(ProviderAdapterError::new(
                                "OpenAI hidden native continuation has visible text",
                            ));
                        }
                        None => {}
                    }
                    replays.insert(decoded.attempt_id, state);
                } else if let Some(replay) = replays.get_mut(attempt_id.as_str()).filter(|replay| {
                    replay
                        .message_texts
                        .contains_key(assistant_item_id.as_str())
                }) {
                    if replay.message_texts[assistant_item_id.as_str()] != *text {
                        return Err(ProviderAdapterError::new(
                            "OpenAI native message text does not match canonical identity",
                        ));
                    }
                    replay
                        .matched_messages
                        .insert(assistant_item_id.as_str().to_owned());
                } else {
                    input.push(json!({"role": "assistant", "content": text}));
                }
            }
            (
                ContextFragmentKind::UserInput,
                ContextFragmentContent::UserInput { text, attachments },
            ) => {
                let mut content = vec![json!({"type":"input_text", "text":text})];
                for attachment in attachments {
                    content.push(json!({
                        "type":"input_text",
                        "text":attachment_description(attachment),
                    }));
                    if attachment.media_type() != "text/plain" {
                        content.push(json!({
                            "type":"input_image",
                            "image_url":format!(
                                "data:{};base64,{}",
                                attachment.media_type(),
                                attachment_base64(attachment),
                            ),
                        }));
                    }
                }
                input.push(json!({"role":"user", "content":content}));
            }
            (
                ContextFragmentKind::ToolCall,
                ContextFragmentContent::ToolCall {
                    tool_call_id,
                    operation,
                    arguments,
                    attempt_id,
                    ..
                },
            ) => {
                if let Some(replay) = replays
                    .get_mut(attempt_id.as_str())
                    .filter(|replay| replay.function_calls.contains_key(tool_call_id.as_str()))
                {
                    let (expected_name, expected_arguments) =
                        &replay.function_calls[tool_call_id.as_str()];
                    let expected_wire_name = if deepseek_responses {
                        tool_names.historical_name(operation)
                    } else {
                        operation.as_str()
                    };
                    if expected_name != expected_wire_name || expected_arguments != arguments {
                        return Err(ProviderAdapterError::new(
                            "OpenAI canonical Tool call does not match its native output",
                        ));
                    }
                    if !replay
                        .matched_function_calls
                        .insert(tool_call_id.as_str().to_owned())
                    {
                        return Err(ProviderAdapterError::new(
                            "OpenAI canonical Tool call is duplicated",
                        ));
                    }
                } else {
                    let wire_name = if deepseek_responses {
                        tool_names.historical_name(operation)
                    } else {
                        operation.as_str()
                    };
                    input.push(json!({
                        "type": "function_call",
                        "call_id": tool_call_id.as_str(),
                        "name": wire_name,
                        "arguments": arguments,
                    }));
                }
            }
            (
                ContextFragmentKind::ToolOutcome,
                ContextFragmentContent::ToolOutcome {
                    tool_call_id,
                    outcome,
                    attempt_id,
                    attachments,
                    ..
                },
            ) => {
                if let Some(replay) = replays
                    .get_mut(attempt_id.as_str())
                    .filter(|replay| replay.function_calls.contains_key(tool_call_id.as_str()))
                    && (!replay
                        .matched_function_calls
                        .contains(tool_call_id.as_str())
                        || !replay
                            .emitted_outcomes
                            .insert(tool_call_id.as_str().to_owned()))
                {
                    return Err(ProviderAdapterError::new(
                        "OpenAI canonical Tool outcome does not match its native call",
                    ));
                }
                let outcome_text = serde_json::to_string(outcome).map_err(|_| {
                    ProviderAdapterError::new("canonical Tool outcome JSON encoding failed")
                })?;
                let output = if attachments.is_empty() {
                    Value::String(outcome_text)
                } else {
                    let mut parts = vec![json!({"type":"input_text", "text":outcome_text})];
                    for attachment in attachments {
                        parts.push(json!({
                            "type":"input_text",
                            "text":attachment_description(attachment),
                        }));
                        if attachment.media_type() != "text/plain" {
                            parts.push(json!({
                                "type":"input_image",
                                "image_url":format!(
                                    "data:{};base64,{}",
                                    attachment.media_type(),
                                    attachment_base64(attachment),
                                ),
                            }));
                        }
                    }
                    Value::Array(parts)
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id.as_str(),
                    "output": output,
                }));
            }
            (_, ContextFragmentContent::Text(_)) => {}
            (_, ContextFragmentContent::AssistantMessage { .. }) => {
                return Err(ProviderAdapterError::new(
                    "assistant message has an invalid context kind",
                ));
            }
            (_, ContextFragmentContent::ToolCall { .. })
            | (_, ContextFragmentContent::ToolOutcome { .. })
            | (_, ContextFragmentContent::UserInput { .. }) => {
                return Err(ProviderAdapterError::new(
                    "context fragment has an invalid OpenAI kind",
                ));
            }
        }
    }
    for replay in replays.values() {
        if replay.matched_messages.len() != replay.message_texts.len()
            || replay.matched_function_calls.len() != replay.function_calls.len()
        {
            return Err(ProviderAdapterError::new(
                "OpenAI native continuation is missing canonical identities",
            ));
        }
    }
    let mut body = json!({
        "model": target.model().as_str(),
        "stream": true,
        "input": input,
    });
    if !deepseek_responses {
        body["store"] = Value::Bool(false);
    }
    if let Some(limit) = max_output_tokens {
        body["max_output_tokens"] = json!(limit);
    }
    if let Some(effort) = reasoning_effort {
        body["reasoning"] = json!({"effort": effort.as_str()});
    }
    if let Some(tier) = service_tier {
        body["service_tier"] = json!(tier.as_str());
    }
    if context.budget_mode() == ContextBudgetMode::Normal && !tools.is_empty() {
        let tools = tools
            .iter()
            .map(|tool| {
                let name = if deepseek_responses {
                    tool_names.wire_name(tool.name()).to_owned()
                } else {
                    tool.name().to_owned()
                };
                json!({
                    "type": "function",
                    "name": name,
                    "description": tool.description(),
                    "parameters": tool.input_schema(),
                })
            })
            .collect::<Vec<_>>();
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = Value::String("auto".to_owned());
        if !deepseek_responses {
            body["parallel_tool_calls"] = Value::Bool(true);
        }
    }
    Ok(body)
}

fn deepseek_responses_input_item(output: &Value) -> Value {
    if output.get("type").and_then(Value::as_str) == Some("reasoning") {
        // DeepSeek accepts the plain-text reasoning content as part of the
        // adjacent assistant message; OpenAI-only summary and encrypted fields
        // are not part of its input contract.
        return json!({"type":"reasoning", "content":output.get("content")});
    }
    output_to_input_item(output)
}

pub(crate) fn anthropic_messages_value(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    context: &CompiledContext,
    reasoning_effort: Option<&crate::NativeReasoningEffort>,
    thinking: Option<&AnthropicThinking>,
    speed: Option<&ProviderSpeed>,
    max_output_tokens: Option<NonZeroU32>,
) -> Result<Value, ProviderAdapterError> {
    let tool_names = ProviderToolNameMap::for_context(tools, context)?;
    let system = context
        .fragments()
        .iter()
        .filter_map(|fragment| match (fragment.kind(), fragment.content()) {
            (
                ContextFragmentKind::AgentInstruction
                | ContextFragmentKind::ProjectInstruction
                | ContextFragmentKind::PersonalInstruction,
                ContextFragmentContent::Text(text),
            ) => Some(json!({"type":"text", "text":text})),
            _ => None,
        })
        .collect::<Vec<_>>();
    let fragments = context.fragments();
    type ToolIdentity = (String, String, String);
    type RoundIdentity = (String, String);
    let mut canonical_calls = HashMap::<ToolIdentity, (String, String)>::new();
    let mut canonical_call_order = HashMap::<RoundIdentity, Vec<ToolIdentity>>::new();
    let mut canonical_outcomes = HashMap::<ToolIdentity, (String, Vec<ContextAttachment>)>::new();
    for fragment in fragments {
        match fragment.content() {
            ContextFragmentContent::ToolCall {
                turn_id,
                attempt_id,
                tool_call_id,
                operation,
                arguments,
                ..
            } => {
                let round_key = (turn_id.as_str().to_owned(), attempt_id.as_str().to_owned());
                let call_key = (
                    round_key.0.clone(),
                    round_key.1.clone(),
                    tool_call_id.as_str().to_owned(),
                );
                if canonical_calls
                    .insert(call_key.clone(), (operation.clone(), arguments.clone()))
                    .is_some()
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic canonical Tool call identity is duplicated",
                    ));
                }
                canonical_call_order
                    .entry(round_key)
                    .or_default()
                    .push(call_key);
            }
            ContextFragmentContent::ToolOutcome {
                turn_id,
                attempt_id,
                tool_call_id,
                outcome,
                attachments,
                ..
            } => {
                let call_key = (
                    turn_id.as_str().to_owned(),
                    attempt_id.as_str().to_owned(),
                    tool_call_id.as_str().to_owned(),
                );
                let serialized = serde_json::to_string(outcome).map_err(|_| {
                    ProviderAdapterError::new("canonical Tool outcome JSON encoding failed")
                })?;
                canonical_outcomes
                    .entry(call_key)
                    .or_insert((serialized, attachments.clone()));
            }
            _ => {}
        }
    }
    let mut messages = Vec::new();
    let mut replayed_attempts = HashSet::<String>::new();
    let mut replayed_calls = HashSet::<(String, String, String)>::new();
    let mut replayed_outcomes = HashSet::<(String, String, String)>::new();
    let mut cursor = 0;
    while cursor < fragments.len() {
        let fragment = &fragments[cursor];
        match (fragment.kind(), fragment.content()) {
            (
                ContextFragmentKind::Summary
                | ContextFragmentKind::UserInput
                | ContextFragmentKind::LocalAction,
                ContextFragmentContent::Text(text),
            ) => {
                messages.push(json!({"role":"user", "content":[{"type":"text", "text":text}]}));
                cursor += 1;
            }
            (
                ContextFragmentKind::UserInput,
                ContextFragmentContent::UserInput { text, attachments },
            ) => {
                let mut content = vec![json!({"type":"text", "text":text})];
                for attachment in attachments {
                    content.push(json!({
                        "type":"text",
                        "text":attachment_description(attachment),
                    }));
                    if attachment.media_type() != "text/plain" {
                        content.push(json!({
                            "type":"image",
                            "source":{
                                "type":"base64",
                                "media_type":attachment.media_type(),
                                "data":attachment_base64(attachment),
                            },
                        }));
                    }
                }
                messages.push(json!({"role":"user", "content":content}));
                cursor += 1;
            }
            (ContextFragmentKind::AssistantText | ContextFragmentKind::ToolCall, _) => {
                let mut content = Vec::new();
                let mut continuation = None;
                let assistant_fragment = fragment.kind() == ContextFragmentKind::AssistantText;
                let mut group_turn_id = None;
                let mut group_attempt_id = None;
                if assistant_fragment {
                    let ContextFragmentContent::AssistantMessage {
                        turn_id,
                        attempt_id,
                        assistant_item_id,
                        text,
                        continuation: assistant_continuation,
                        ..
                    } = fragment.content()
                    else {
                        return Err(ProviderAdapterError::new(
                            "Anthropic assistant fragment has unsupported content",
                        ));
                    };
                    group_turn_id = Some(turn_id.clone());
                    group_attempt_id = Some(attempt_id.clone());
                    if let Some(value) = assistant_continuation {
                        let native = permits_native_replay(target, value)?;
                        let mut decoded =
                            crate::anthropic_parts::decode_continuation(value.as_str())?;
                        if decoded.attempt_id != attempt_id.as_str()
                            || decoded.assistant_item_id != assistant_item_id.as_str()
                        {
                            return Err(ProviderAdapterError::new(
                                "Anthropic native continuation identity does not match its assistant item",
                            ));
                        }
                        if !replayed_attempts.insert(decoded.attempt_id.clone()) {
                            return Err(ProviderAdapterError::new(
                                "Anthropic native continuation is duplicated for an attempt",
                            ));
                        }
                        let visible_text = decoded
                            .content
                            .iter()
                            .filter_map(|block| {
                                (block.get("type").and_then(Value::as_str) == Some("text"))
                                    .then(|| block.get("text").and_then(Value::as_str))
                                    .flatten()
                            })
                            .collect::<String>();
                        if visible_text != *text {
                            return Err(ProviderAdapterError::new(
                                "Anthropic native continuation text does not match canonical text",
                            ));
                        }
                        if !native {
                            if decoded.content.iter().any(|block| {
                                matches!(
                                    block["type"].as_str(),
                                    Some("thinking" | "redacted_thinking")
                                )
                            }) {
                                require_snapshot_for_private_state(target, value)?;
                            }
                            // Preserve the order of interleaved Tool blocks and the wire IDs
                            // paired with their results. Drop all other native fields.
                            decoded.content.retain_mut(|block| {
                                let fields: &[&str] = match block["type"].as_str() {
                                    Some("text") => &["type", "text"],
                                    Some("tool_use") => &["type", "id", "name", "input"],
                                    _ => return false,
                                };
                                block
                                    .as_object_mut()
                                    .expect("decoded block is an object")
                                    .retain(|key, _| fields.contains(&key.as_str()));
                                true
                            });
                        }
                        continuation = Some((turn_id.clone(), attempt_id.clone(), decoded));
                    } else if !text.is_empty() {
                        content.push(json!({"type":"text", "text":text}));
                    }
                    cursor += 1;
                } else {
                    if let ContextFragmentContent::ToolCall {
                        turn_id,
                        attempt_id,
                        ..
                    } = fragment.content()
                    {
                        group_turn_id = Some(turn_id.clone());
                        group_attempt_id = Some(attempt_id.clone());
                    }
                }
                while let Some(fragment) = fragments.get(cursor) {
                    let ContextFragmentContent::ToolCall {
                        turn_id,
                        attempt_id,
                        tool_call_id,
                        operation,
                        arguments,
                        ..
                    } = fragment.content()
                    else {
                        break;
                    };
                    if group_turn_id.as_ref() != Some(turn_id)
                        || group_attempt_id.as_ref() != Some(attempt_id)
                    {
                        break;
                    }
                    let call_key = (
                        turn_id.as_str().to_owned(),
                        attempt_id.as_str().to_owned(),
                        tool_call_id.as_str().to_owned(),
                    );
                    if continuation.is_none() && !replayed_calls.contains(&call_key) {
                        content.push(json!({
                            "type":"tool_use",
                            "id":tool_call_id.as_str(),
                            "name":tool_names.historical_name(operation),
                            "input":serde_json::from_str::<Value>(arguments).map_err(|_| {
                                ProviderAdapterError::new("canonical Tool arguments are invalid")
                            })?,
                        }));
                    }
                    cursor += 1;
                }
                if let Some((turn_id, attempt_id, decoded)) = continuation {
                    let native_content = decoded.content;
                    let expected_calls = decoded.tool_uses.len();
                    let native_calls = decoded
                        .tool_uses
                        .iter()
                        .map(|call| (call.canonical_id.as_str(), call))
                        .collect::<HashMap<_, _>>();
                    let mut matched_calls = HashSet::new();
                    let mut outcomes = Vec::new();
                    let round_key = (turn_id.as_str().to_owned(), attempt_id.as_str().to_owned());
                    for call_key in canonical_call_order
                        .get(&round_key)
                        .cloned()
                        .unwrap_or_default()
                    {
                        let (operation, arguments) =
                            canonical_calls.get(&call_key).ok_or_else(|| {
                                ProviderAdapterError::new(
                                    "Anthropic canonical Tool call identity is missing",
                                )
                            })?;
                        let Some(call) = native_calls.get(call_key.2.as_str()) else {
                            return Err(ProviderAdapterError::new(
                                "Anthropic native Tool call has no canonical identity",
                            ));
                        };
                        if !matched_calls.insert(call.canonical_id.clone())
                            || call.canonical_name != operation.as_str()
                            || call.input
                                != serde_json::from_str::<Value>(arguments).map_err(|_| {
                                    ProviderAdapterError::new(
                                        "canonical Tool arguments are invalid",
                                    )
                                })?
                        {
                            return Err(ProviderAdapterError::new(
                                "Anthropic native Tool call identity is duplicated or changed",
                            ));
                        }
                        replayed_calls.insert(call_key.clone());
                        if let Some((serialized_outcome, attachments)) =
                            canonical_outcomes.get(&call_key)
                        {
                            replayed_outcomes.insert(call_key);
                            outcomes.push((
                                call.block_index,
                                json!({
                                    "type":"tool_result",
                                    "tool_use_id":call.id,
                                    "content":anthropic_result_content(serialized_outcome, attachments),
                                }),
                            ));
                        }
                    }
                    if matched_calls.len() != expected_calls {
                        return Err(ProviderAdapterError::new(
                            "Anthropic native continuation is missing canonical Tool calls",
                        ));
                    }
                    outcomes.sort_by_key(|(block_index, _)| *block_index);
                    if expected_calls > 0 && outcomes.len() != expected_calls {
                        return Err(ProviderAdapterError::new(
                            "Anthropic native continuation is missing Tool results",
                        ));
                    }
                    for (_block_index, outcome) in outcomes {
                        // Outcomes are emitted as one following user message below.
                        content.push(outcome);
                    }
                    if !native_content.is_empty() {
                        messages.push(json!({"role":"assistant", "content":native_content}));
                    }
                    if !content.is_empty() {
                        messages.push(json!({"role":"user", "content":content}));
                    }
                } else if !content.is_empty() {
                    messages.push(json!({"role":"assistant", "content":content}));
                }
            }
            (ContextFragmentKind::ToolOutcome, _) => {
                let mut content = Vec::new();
                while let Some(fragment) = fragments.get(cursor)
                    && fragment.kind() == ContextFragmentKind::ToolOutcome
                {
                    let ContextFragmentContent::ToolOutcome {
                        turn_id,
                        attempt_id,
                        tool_call_id,
                        outcome,
                        attachments,
                        ..
                    } = fragment.content()
                    else {
                        unreachable!()
                    };
                    if !replayed_outcomes.contains(&(
                        turn_id.as_str().to_owned(),
                        attempt_id.as_str().to_owned(),
                        tool_call_id.as_str().to_owned(),
                    )) {
                        let serialized_outcome = serde_json::to_string(outcome).map_err(|_| {
                            ProviderAdapterError::new("canonical Tool outcome JSON encoding failed")
                        })?;
                        content.push(json!({
                            "type":"tool_result",
                            "tool_use_id":tool_call_id.as_str(),
                            "content":anthropic_result_content(&serialized_outcome, attachments),
                        }));
                    }
                    cursor += 1;
                }
                if !content.is_empty() {
                    messages.push(json!({"role":"user", "content":content}));
                }
            }
            _ => cursor += 1,
        }
    }
    let mut body = json!({
        "model":target.model().as_str(),
        "max_tokens":max_output_tokens.unwrap_or(CODING_OUTPUT_TOKENS),
        "stream":true,
        "messages":messages,
    });
    if let Some(thinking) = thinking {
        let output_tokens = max_output_tokens.map_or(CODING_OUTPUT_TOKENS.get(), NonZeroU32::get);
        thinking.validate_for_output(output_tokens)?;
        body["thinking"] = match thinking {
            AnthropicThinking::Adaptive => {
                json!({"type":"adaptive", "block_binding":{"prefix_mismatch_behavior":"drop_block"}})
            }
            AnthropicThinking::Enabled { budget_tokens } => json!({
                "type":"enabled",
                "budget_tokens":budget_tokens,
                "block_binding":{"prefix_mismatch_behavior":"drop_block"}
            }),
        };
    }
    if let Some(effort) = reasoning_effort {
        body["output_config"] = json!({"effort": effort.as_str()});
    }
    if let Some(speed) = speed {
        body["speed"] = json!(speed.as_str());
    }
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if context.budget_mode() == ContextBudgetMode::Normal && !tools.is_empty() {
        let tools = tools
            .iter()
            .map(|tool| {
                json!({
                    "name":tool_names.wire_name(tool.name()),
                    "description":tool.description(),
                    "input_schema":tool.input_schema(),
                })
            })
            .collect::<Vec<_>>();
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = json!({"type":"auto"});
    }
    Ok(body)
}

fn flush_gemini_function_responses(contents: &mut Vec<Value>, replay_calls: &mut [ReplayCall]) {
    let parts = replay_calls
        .iter_mut()
        .filter_map(|call| call.response_pending.take())
        .collect::<Vec<_>>();
    if !parts.is_empty() {
        contents.push(json!({"role":"user", "parts":parts}));
    }
}

fn gemini_function_response(
    name: &str,
    id: Option<&str>,
    outcome: &CanonicalToolOutcome,
    attachments: &[ContextAttachment],
) -> Value {
    let mut response_body = json!({"outcome":outcome});
    let mut parts = Vec::new();
    if !attachments.is_empty() {
        let mut references = Vec::new();
        for (index, attachment) in attachments.iter().enumerate() {
            let display_name = if index == 0 {
                attachment.display_name().to_owned()
            } else {
                format!("{} {}", attachment.display_name(), index + 1)
            };
            references.push(json!({"$ref":display_name}));
            parts.push(json!({
                "inlineData":{
                    "mimeType":attachment.media_type(),
                    "data":attachment_base64(attachment),
                    "displayName":display_name,
                },
            }));
        }
        response_body["attachments"] = Value::Array(references);
    }
    let mut response = json!({"name":name, "response":response_body});
    if let Some(id) = id {
        response["id"] = json!(id);
    }
    if !parts.is_empty() {
        response["parts"] = Value::Array(parts);
    }
    json!({"functionResponse":response})
}

pub(crate) fn encode_gemini_request(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    request: &ProviderRequest,
    thinking: Option<&GeminiThinking>,
    max_output_tokens: Option<NonZeroU32>,
) -> Result<EncodedProviderRequest, ProviderAdapterError> {
    let (value, tool_names) = gemini_value_with_names(
        target,
        tools,
        request_context(request)?,
        thinking,
        max_output_tokens,
    )?;
    EncodedProviderRequest::gemini(target, &value, tool_names)
}

pub(crate) fn gemini_value(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    context: &CompiledContext,
    thinking: Option<&GeminiThinking>,
    max_output_tokens: Option<NonZeroU32>,
) -> Result<Value, ProviderAdapterError> {
    gemini_value_with_names(target, tools, context, thinking, max_output_tokens)
        .map(|(value, _)| value)
}

fn gemini_value_with_names(
    target: &ProviderTargetV1,
    tools: &[ProviderToolDefinition],
    context: &CompiledContext,
    thinking: Option<&GeminiThinking>,
    max_output_tokens: Option<NonZeroU32>,
) -> Result<(Value, ProviderToolNameMap), ProviderAdapterError> {
    let tool_name_map = ProviderToolNameMap::for_context(tools, context)?;
    let mut replay_calls = Vec::<ReplayCall>::new();
    let mut system_parts = Vec::new();
    let fragments = context.fragments();
    let mut contents = Vec::new();
    let mut cursor = 0;
    while cursor < fragments.len() {
        let fragment = &fragments[cursor];
        match (fragment.kind(), fragment.content()) {
            (
                ContextFragmentKind::AgentInstruction
                | ContextFragmentKind::ProjectInstruction
                | ContextFragmentKind::PersonalInstruction,
                ContextFragmentContent::Text(text),
            ) => {
                system_parts.push(json!({"text":text}));
                cursor += 1;
            }
            (
                ContextFragmentKind::Summary
                | ContextFragmentKind::UserInput
                | ContextFragmentKind::LocalAction,
                ContextFragmentContent::Text(text),
            ) => {
                flush_gemini_function_responses(&mut contents, &mut replay_calls);
                contents.push(json!({"role":"user", "parts":[{"text":text}]}));
                cursor += 1;
            }
            (
                ContextFragmentKind::UserInput,
                ContextFragmentContent::UserInput { text, attachments },
            ) => {
                flush_gemini_function_responses(&mut contents, &mut replay_calls);
                let mut parts = vec![json!({"text":text})];
                for attachment in attachments {
                    parts.push(json!({"text":attachment_description(attachment)}));
                    if attachment.media_type() != "text/plain" {
                        parts.push(json!({
                            "inlineData":{
                                "mimeType":attachment.media_type(),
                                "data":attachment_base64(attachment),
                            },
                        }));
                    }
                }
                contents.push(json!({"role":"user", "parts":parts}));
                cursor += 1;
            }
            (ContextFragmentKind::AssistantText | ContextFragmentKind::ToolCall, _) => {
                let mut parts = Vec::new();
                if fragment.kind() == ContextFragmentKind::AssistantText {
                    match fragment.content() {
                        ContextFragmentContent::AssistantMessage {
                            text,
                            continuation: Some(continuation),
                            ..
                        } => {
                            let native = permits_native_replay(target, continuation)?;
                            let decoded = decode_continuation(continuation.as_str())?;
                            if decoded.visible_text != *text {
                                return Err(ProviderAdapterError::new(
                                    "Gemini native continuation visible text does not match canonical text",
                                ));
                            }
                            for call in decoded.calls {
                                if replay_calls.iter().any(|existing: &ReplayCall| {
                                    existing.attempt_id == call.attempt_id
                                        && existing.canonical_id == call.canonical_id
                                }) {
                                    return Err(ProviderAdapterError::new(
                                        "Gemini native continuation duplicates a canonical Tool call",
                                    ));
                                }
                                replay_calls.push(call);
                            }
                            if native {
                                parts.extend(decoded.parts);
                            } else {
                                for mut part in decoded.parts {
                                    if let Some(call) = part.get_mut("functionCall") {
                                        call.as_object_mut()
                                            .expect("decoded function call is an object")
                                            .retain(|key, _| {
                                                matches!(key.as_str(), "id" | "name" | "args")
                                            });
                                        parts.push(json!({"functionCall":call}));
                                    } else if part["thought"] != true
                                        && let Some(text) = part["text"].as_str()
                                        && !text.is_empty()
                                    {
                                        parts.push(json!({"text":text}));
                                    }
                                }
                            }
                        }
                        ContextFragmentContent::AssistantMessage {
                            text,
                            continuation: None,
                            ..
                        }
                        | ContextFragmentContent::Text(text) => {
                            if !text.is_empty() {
                                parts.push(json!({"text":text}));
                            }
                        }
                        ContextFragmentContent::ToolCall { .. }
                        | ContextFragmentContent::ToolOutcome { .. }
                        | ContextFragmentContent::UserInput { .. } => unreachable!(),
                    }
                    cursor += 1;
                }
                while let Some(fragment) = fragments.get(cursor)
                    && fragment.kind() == ContextFragmentKind::ToolCall
                {
                    let ContextFragmentContent::ToolCall {
                        attempt_id,
                        tool_call_id,
                        operation,
                        arguments,
                        ..
                    } = fragment.content()
                    else {
                        unreachable!()
                    };
                    let arguments_value = serde_json::from_str::<Value>(arguments)
                        .ok()
                        .filter(Value::is_object)
                        .ok_or_else(|| {
                            ProviderAdapterError::new("canonical Tool arguments are invalid")
                        })?;
                    let existing = replay_calls.iter().position(|call| {
                        call.attempt_id == attempt_id.as_str()
                            && call.canonical_id == tool_call_id.as_str()
                            && !call.model_seen
                    });
                    if let Some(index) = existing {
                        let call = &mut replay_calls[index];
                        if call.canonical_name != operation.as_str()
                            || call.arguments != arguments_value
                        {
                            return Err(ProviderAdapterError::new(
                                "Gemini canonical Tool call does not match its native part",
                            ));
                        }
                        call.model_seen = true;
                    } else if replay_calls.iter().any(|call| {
                        call.attempt_id == attempt_id.as_str()
                            && call.canonical_id == tool_call_id.as_str()
                    }) {
                        return Err(ProviderAdapterError::new(
                            "Gemini canonical Tool call is out of native part order or duplicated",
                        ));
                    } else {
                        let wire_name = tool_name_map.historical_name(operation);
                        replay_calls.push(ReplayCall {
                            attempt_id: attempt_id.as_str().to_owned(),
                            canonical_id: tool_call_id.as_str().to_owned(),
                            canonical_name: operation.clone(),
                            arguments: arguments_value.clone(),
                            wire_name: wire_name.to_owned(),
                            wire_id: Some(tool_call_id.as_str().to_owned()),
                            model_seen: true,
                            outcome_seen: false,
                            response_pending: None,
                        });
                        parts.push(json!({"functionCall":{
                            "id":tool_call_id.as_str(),
                            "name":wire_name,
                            "args":arguments_value,
                        }}));
                    }
                    cursor += 1;
                }
                if !parts.is_empty() {
                    flush_gemini_function_responses(&mut contents, &mut replay_calls);
                    contents.push(json!({"role":"model", "parts":parts}));
                }
            }
            (ContextFragmentKind::ToolOutcome, _) => {
                while let Some(fragment) = fragments.get(cursor)
                    && fragment.kind() == ContextFragmentKind::ToolOutcome
                {
                    let ContextFragmentContent::ToolOutcome {
                        attempt_id,
                        tool_call_id,
                        outcome,
                        attachments,
                        ..
                    } = fragment.content()
                    else {
                        unreachable!()
                    };
                    let call = replay_calls
                        .iter_mut()
                        .find(|call| {
                            call.attempt_id == attempt_id.as_str()
                                && call.canonical_id == tool_call_id.as_str()
                                && call.model_seen
                                && !call.outcome_seen
                        })
                        .ok_or_else(|| {
                            ProviderAdapterError::new(
                                "canonical Tool outcome has no preceding Gemini Tool call",
                            )
                        })?;
                    call.outcome_seen = true;
                    call.response_pending = Some(gemini_function_response(
                        &call.wire_name,
                        call.wire_id.as_deref(),
                        outcome,
                        attachments,
                    ));
                    cursor += 1;
                }
            }
            _ => cursor += 1,
        }
    }
    if replay_calls.iter().any(|call| !call.model_seen) {
        return Err(ProviderAdapterError::new(
            "Gemini native continuation has an unbound canonical Tool call",
        ));
    }
    flush_gemini_function_responses(&mut contents, &mut replay_calls);
    let mut body = json!({"contents":contents});
    if !system_parts.is_empty() {
        body["systemInstruction"] = json!({"parts":system_parts});
    }
    if context.budget_mode() == ContextBudgetMode::Normal && !tools.is_empty() {
        let declarations = tools
            .iter()
            .map(|tool| {
                json!({
                    "name":tool_name_map.wire_name(tool.name()),
                    "description":tool.description(),
                    "parameters":tool.input_schema(),
                })
            })
            .collect::<Vec<_>>();
        let mut group = serde_json::Map::new();
        group.insert(
            "functionDeclarations".to_owned(),
            Value::Array(declarations),
        );
        body["tools"] = Value::Array(vec![Value::Object(group)]);
    }
    let mut generation_config = serde_json::Map::new();
    if let Some(limit) = max_output_tokens {
        generation_config.insert("maxOutputTokens".to_owned(), json!(limit));
    }
    if let Some(thinking) = thinking {
        let thinking_config = if let Some(level) = thinking.level_value() {
            json!({"thinkingLevel": level})
        } else if let Some(budget_tokens) = thinking.budget_tokens() {
            json!({"thinkingBudget": budget_tokens})
        } else {
            unreachable!("validated Gemini thinking selection has a value")
        };
        generation_config.insert("thinkingConfig".to_owned(), thinking_config);
    }
    if !generation_config.is_empty() {
        body["generationConfig"] = Value::Object(generation_config);
    }
    Ok((body, tool_name_map))
}

struct ChatResponseGroup<'a> {
    first_index: usize,
    content: &'a str,
    continuation: Option<&'a str>,
    tool_calls: Vec<ChatToolCall<'a>>,
    outcomes: Vec<ChatToolOutcome<'a>>,
}

struct ChatToolCall<'a> {
    tool_call_id: &'a str,
    operation: &'a str,
    arguments: &'a str,
}

struct ChatToolOutcome<'a> {
    tool_call_id: &'a str,
    fragment_index: usize,
}

#[derive(Clone, Copy)]
enum ChatContinuationField {
    ReasoningContent,
    Reasoning,
}

fn chat_messages(
    target: &ProviderTargetV1,
    context: &CompiledContext,
    tool_names: &ProviderToolNameMap,
    continuation_field: Option<ChatContinuationField>,
) -> Result<Vec<Value>, ProviderAdapterError> {
    let fragments = context.fragments();
    let mut groups = Vec::<ChatResponseGroup<'_>>::new();
    let mut assistant_groups = HashSet::<(&str, &str, &str)>::new();
    let mut active_groups = HashMap::<(&str, &str), usize>::new();
    let mut call_groups = HashMap::<(&str, &str, &str), usize>::new();

    // First collect each response by its existing Core identity. Tool calls
    // have no assistant-item ID, so they attach to the most recent assistant
    // in the same turn/attempt. A tool-only response starts at its first call.
    for (index, fragment) in fragments.iter().enumerate() {
        match (fragment.kind(), fragment.content()) {
            (
                ContextFragmentKind::AssistantText,
                ContextFragmentContent::AssistantMessage {
                    turn_id,
                    attempt_id,
                    assistant_item_id,
                    text,
                    continuation,
                },
            ) => {
                if continuation.is_some() && continuation_field.is_none() {
                    return Err(ProviderAdapterError::new(
                        "native assistant continuation is unsupported by this adapter",
                    ));
                }
                let key = (
                    turn_id.as_str(),
                    attempt_id.as_str(),
                    assistant_item_id.as_str(),
                );
                if !assistant_groups.insert(key) {
                    return Err(ProviderAdapterError::new(
                        "assistant item identity is duplicated in context",
                    ));
                }
                let group_index = groups.len();
                groups.push(ChatResponseGroup {
                    first_index: index,
                    content: text.as_str(),
                    continuation: match continuation {
                        Some(value) if permits_native_replay(target, value)? => {
                            Some(value.as_str())
                        }
                        _ => None,
                    },
                    tool_calls: Vec::new(),
                    outcomes: Vec::new(),
                });
                active_groups.insert((key.0, key.1), group_index);
            }
            (
                ContextFragmentKind::ToolCall,
                ContextFragmentContent::ToolCall {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    operation,
                    arguments,
                },
            ) => {
                let response_key = (turn_id.as_str(), attempt_id.as_str());
                let group_index = if let Some(group_index) = active_groups.get(&response_key) {
                    *group_index
                } else {
                    let group_index = groups.len();
                    groups.push(ChatResponseGroup {
                        first_index: index,
                        content: "",
                        continuation: None,
                        tool_calls: Vec::new(),
                        outcomes: Vec::new(),
                    });
                    active_groups.insert(response_key, group_index);
                    group_index
                };
                let call_key = (turn_id.as_str(), attempt_id.as_str(), tool_call_id.as_str());
                if call_groups.insert(call_key, group_index).is_some() {
                    return Err(ProviderAdapterError::new(
                        "Chat Completions Tool call identity is duplicated in context",
                    ));
                }
                groups[group_index].tool_calls.push(ChatToolCall {
                    tool_call_id: tool_call_id.as_str(),
                    operation: operation.as_str(),
                    arguments: arguments.as_str(),
                });
            }
            (
                ContextFragmentKind::ToolOutcome,
                ContextFragmentContent::ToolOutcome {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    ..
                },
            ) => {
                let call_key = (turn_id.as_str(), attempt_id.as_str(), tool_call_id.as_str());
                if let Some(group_index) = call_groups.get(&call_key).copied() {
                    let group = &mut groups[group_index];
                    group.outcomes.push(ChatToolOutcome {
                        tool_call_id: tool_call_id.as_str(),
                        fragment_index: index,
                    });
                }
            }
            _ => {}
        }
    }

    let mut groups_at_start = HashMap::<usize, usize>::new();
    for (group_index, group) in groups.iter().enumerate() {
        groups_at_start.insert(group.first_index, group_index);
    }

    let mut messages = Vec::new();
    for (index, fragment) in fragments.iter().enumerate() {
        if let Some(group_index) = groups_at_start.get(&index).copied() {
            let group = &groups[group_index];
            let mut message = json!({"role":"assistant", "content":group.content});
            match continuation_field {
                Some(ChatContinuationField::ReasoningContent) => {
                    // Older assistant history has no native reasoning. Sending an
                    // explicit empty field is the provider's required replay form.
                    message["reasoning_content"] = json!(group.continuation.unwrap_or(""));
                }
                Some(ChatContinuationField::Reasoning) => {
                    if let Some(continuation) = group.continuation {
                        message["reasoning"] = json!(continuation);
                    }
                }
                None => {}
            }
            if !group.tool_calls.is_empty() {
                message["tool_calls"] = Value::Array(
                    group
                        .tool_calls
                        .iter()
                        .map(|call| {
                            let wire_name = tool_names.historical_name(call.operation);
                            json!({
                                "id":call.tool_call_id,
                                "type":"function",
                                "function":{"name":wire_name, "arguments":call.arguments},
                            })
                        })
                        .collect(),
                );
            }
            if !group.content.is_empty()
                || group.continuation.is_some()
                || !group.tool_calls.is_empty()
            {
                messages.push(message);
            }
            for outcome in &group.outcomes {
                let content = match fragments[outcome.fragment_index].content() {
                    ContextFragmentContent::ToolOutcome { outcome, .. } => {
                        serde_json::to_string(outcome).map_err(|_| {
                            ProviderAdapterError::new("canonical Tool outcome JSON encoding failed")
                        })?
                    }
                    _ => unreachable!("collected outcome indexes refer to immutable outcomes"),
                };
                messages.push(json!({
                    "role":"tool",
                    "tool_call_id":outcome.tool_call_id,
                    "content":content,
                }));
            }
        }

        match (fragment.kind(), fragment.content()) {
            (
                ContextFragmentKind::AgentInstruction
                | ContextFragmentKind::ProjectInstruction
                | ContextFragmentKind::PersonalInstruction,
                ContextFragmentContent::Text(text),
            ) => messages.push(json!({"role":"system", "content":text})),
            (
                ContextFragmentKind::Summary
                | ContextFragmentKind::UserInput
                | ContextFragmentKind::LocalAction,
                ContextFragmentContent::Text(text),
            ) => messages.push(json!({"role":"user", "content":text})),
            (
                ContextFragmentKind::UserInput,
                ContextFragmentContent::UserInput { text, attachments },
            ) => {
                let mut content = vec![json!({"type":"text", "text":text})];
                for attachment in attachments {
                    content.push(json!({
                        "type":"text",
                        "text":attachment_description(attachment),
                    }));
                    if attachment.media_type() != "text/plain" {
                        content.push(json!({
                            "type":"image_url",
                            "image_url":{
                                "url":format!(
                                    "data:{};base64,{}",
                                    attachment.media_type(),
                                    attachment_base64(attachment),
                                ),
                            },
                        }));
                    }
                }
                messages.push(json!({"role":"user", "content":content}));
            }
            (
                ContextFragmentKind::ToolOutcome,
                ContextFragmentContent::ToolOutcome {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    outcome,
                    ..
                },
            ) if !call_groups.contains_key(&(
                turn_id.as_str(),
                attempt_id.as_str(),
                tool_call_id.as_str(),
            )) =>
            {
                messages.push(json!({
                    "role":"tool",
                    "tool_call_id":tool_call_id.as_str(),
                    "content":serde_json::to_string(outcome).map_err(|_| {
                        ProviderAdapterError::new("canonical Tool outcome JSON encoding failed")
                    })?,
                }));
            }
            _ => {}
        }
    }
    Ok(messages)
}
