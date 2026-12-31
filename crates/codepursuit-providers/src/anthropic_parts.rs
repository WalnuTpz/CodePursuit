use crate::common::ProviderAdapterError;
use codepursuit_core::AssistantContinuation;
use codepursuit_protocol::{AssistantItemId, ModelAttemptId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const CONTINUATION_SCHEMA: &str = "skein.anthropic.messages.content.v1";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinuationCarrier {
    schema: String,
    #[serde(rename = "attemptId")]
    attempt_id: String,
    #[serde(rename = "assistantItemId")]
    assistant_item_id: String,
    content: Vec<Value>,
    #[serde(rename = "toolUses")]
    tool_uses: Vec<ToolBinding>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolBinding {
    #[serde(rename = "blockIndex")]
    block_index: usize,
    #[serde(rename = "canonicalId")]
    canonical_id: String,
    #[serde(rename = "canonicalName")]
    canonical_name: String,
}

#[derive(Debug, Clone)]
pub(crate) struct DecodedToolUse {
    pub(crate) block_index: usize,
    pub(crate) id: String,
    pub(crate) input: Value,
    pub(crate) canonical_id: String,
    pub(crate) canonical_name: String,
}

pub(crate) struct DecodedContinuation {
    pub(crate) attempt_id: String,
    pub(crate) assistant_item_id: String,
    pub(crate) content: Vec<Value>,
    pub(crate) tool_uses: Vec<DecodedToolUse>,
}

pub(crate) fn encode_continuation(
    attempt_id: &ModelAttemptId,
    assistant_item_id: &AssistantItemId,
    content: Vec<Value>,
    bindings: Vec<(usize, String, String)>,
) -> Result<AssistantContinuation, ProviderAdapterError> {
    let tool_uses = bindings
        .into_iter()
        .map(|(block_index, canonical_id, canonical_name)| ToolBinding {
            block_index,
            canonical_id,
            canonical_name,
        })
        .collect();
    serde_json::to_string(&ContinuationCarrier {
        schema: CONTINUATION_SCHEMA.to_owned(),
        attempt_id: attempt_id.as_str().to_owned(),
        assistant_item_id: assistant_item_id.as_str().to_owned(),
        content,
        tool_uses,
    })
    .map(AssistantContinuation::new)
    .map_err(|_| ProviderAdapterError::new("Anthropic native continuation cannot be encoded"))
}

pub(crate) fn decode_continuation(
    value: &str,
) -> Result<DecodedContinuation, ProviderAdapterError> {
    let carrier = serde_json::from_str::<ContinuationCarrier>(value).map_err(|_| {
        ProviderAdapterError::new("Anthropic native continuation carrier is invalid")
    })?;
    if carrier.schema != CONTINUATION_SCHEMA
        || carrier.attempt_id.is_empty()
        || carrier.assistant_item_id.is_empty()
    {
        return Err(ProviderAdapterError::new(
            "Anthropic native continuation schema or identity is unsupported",
        ));
    }

    let mut raw_tools = Vec::new();
    let mut raw_tool_ids = HashSet::new();
    for (block_index, block) in carrier.content.iter().enumerate() {
        let object = block.as_object().ok_or_else(|| {
            ProviderAdapterError::new("Anthropic native continuation block is not an object")
        })?;
        match object.get("type").and_then(Value::as_str) {
            Some("text") => {
                if object.get("text").and_then(Value::as_str).is_none() {
                    return Err(ProviderAdapterError::new(
                        "Anthropic native text block is not reconstructable",
                    ));
                }
            }
            Some("thinking") => {
                if object.get("thinking").and_then(Value::as_str).is_none()
                    || object
                        .get("signature")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic native thinking block is not reconstructable",
                    ));
                }
            }
            Some("redacted_thinking") => {
                if object
                    .get("data")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err(ProviderAdapterError::new(
                        "Anthropic redacted thinking block is not reconstructable",
                    ));
                }
            }
            Some("tool_use") => {
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ProviderAdapterError::new("Anthropic native Tool block identity is missing")
                    })?;
                let wire_name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ProviderAdapterError::new("Anthropic native Tool block name is missing")
                    })?;
                let input = object.get("input").cloned().ok_or_else(|| {
                    ProviderAdapterError::new("Anthropic native Tool block input is missing")
                })?;
                if !input.is_object() {
                    return Err(ProviderAdapterError::new(
                        "Anthropic native Tool block input is not an object",
                    ));
                }
                if !raw_tool_ids.insert(id) {
                    return Err(ProviderAdapterError::new(
                        "Anthropic native Tool block identity is duplicated",
                    ));
                }
                raw_tools.push((block_index, id.to_owned(), wire_name.to_owned(), input));
            }
            Some(_) | None => {
                return Err(ProviderAdapterError::new(
                    "Anthropic native continuation contains unsupported content",
                ));
            }
        }
    }

    let mut bound = HashSet::new();
    let mut canonical_ids = HashSet::new();
    let mut tool_uses = Vec::with_capacity(carrier.tool_uses.len());
    for binding in carrier.tool_uses {
        if binding.canonical_id.is_empty()
            || binding.canonical_name.is_empty()
            || !bound.insert(binding.block_index)
            || !canonical_ids.insert(binding.canonical_id.clone())
        {
            return Err(ProviderAdapterError::new(
                "Anthropic native Tool binding is duplicated or empty",
            ));
        }
        let Some((_, id, _wire_name, input)) = raw_tools
            .iter()
            .find(|(block_index, ..)| *block_index == binding.block_index)
        else {
            return Err(ProviderAdapterError::new(
                "Anthropic native Tool binding does not identify a Tool block",
            ));
        };
        if binding.canonical_id != *id {
            return Err(ProviderAdapterError::new(
                "Anthropic native Tool binding identity does not match its block",
            ));
        }
        tool_uses.push(DecodedToolUse {
            block_index: binding.block_index,
            id: id.clone(),
            input: input.clone(),
            canonical_id: binding.canonical_id,
            canonical_name: binding.canonical_name,
        });
    }
    if bound.len() != raw_tools.len() {
        return Err(ProviderAdapterError::new(
            "Anthropic native continuation has an unbound Tool block",
        ));
    }

    Ok(DecodedContinuation {
        attempt_id: carrier.attempt_id,
        assistant_item_id: carrier.assistant_item_id,
        content: carrier.content,
        tool_uses,
    })
}
