use crate::common::{MAX_NATIVE_REQUEST_BYTES, ProviderAdapterError};
use codepursuit_core::{
    AccountProfileIdentity, AssistantContinuation, ProviderContinuationCheckpoint,
    ProviderContinuationInput, ProviderTargetV1,
};
use codepursuit_protocol::ModelAttemptId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(crate) const CONTINUATION_SCHEMA: &str = "skein.gemini.generate_content.parts.v1";
const INPUT_SCHEMA: &str = "codepursuit.gemini.generate_content.long_decode.input.v1";
const CHECKPOINT_SCHEMA: &str = "codepursuit.gemini.generate_content.long_decode.checkpoint.v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeminiTarget {
    provider_kind: String,
    origin: String,
    base_path: String,
    destination_fingerprint: String,
    account_profile: Option<String>,
    surface: String,
    surface_revision: String,
    model: String,
    transport_fingerprint: String,
}

impl GeminiTarget {
    pub(crate) fn from_target(target: &ProviderTargetV1) -> Self {
        Self {
            provider_kind: target.provider_kind().as_str().to_owned(),
            origin: target.endpoint().origin().to_owned(),
            base_path: target.endpoint().base_path().to_owned(),
            destination_fingerprint: target.endpoint().destination_fingerprint().to_owned(),
            account_profile: match target.account_profile() {
                AccountProfileIdentity::Anonymous => None,
                AccountProfileIdentity::Profile(profile) => Some(profile.as_str().to_owned()),
            },
            surface: target.api_surface().name().to_owned(),
            surface_revision: target.api_surface().revision().to_owned(),
            model: target.model().as_str().to_owned(),
            transport_fingerprint: target.transport_options_fingerprint().as_str().to_owned(),
        }
    }

    pub(crate) fn matches(&self, target: &ProviderTargetV1) -> bool {
        *self == Self::from_target(target)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeminiOriginalInput {
    schema: String,
    pub(crate) body: String,
    pub(crate) target: GeminiTarget,
    pub(crate) tool_names: HashMap<String, String>,
}

impl GeminiOriginalInput {
    pub(crate) fn capture(
        body: &[u8],
        target: &ProviderTargetV1,
        tool_names: HashMap<String, String>,
    ) -> Result<Self, ProviderAdapterError> {
        let body = std::str::from_utf8(body)
            .map_err(|_| ProviderAdapterError::new("Gemini encoded request is not UTF-8"))?;
        Ok(Self {
            schema: INPUT_SCHEMA.to_owned(),
            body: body.to_owned(),
            target: GeminiTarget::from_target(target),
            tool_names,
        })
    }

    pub(crate) fn into_opaque(self) -> Result<ProviderContinuationInput, ProviderAdapterError> {
        let value = serde_json::to_string(&self).map_err(|_| {
            ProviderAdapterError::new("Gemini continuation input cannot be encoded")
        })?;
        ProviderContinuationInput::new(value).map_err(|_| {
            ProviderAdapterError::new("Gemini continuation input exceeds the byte limit")
        })
    }

    pub(crate) fn decode(value: &ProviderContinuationInput) -> Result<Self, ProviderAdapterError> {
        let input: Self = serde_json::from_str(value.as_str())
            .map_err(|_| ProviderAdapterError::new("Gemini continuation input is invalid"))?;
        if input.schema != INPUT_SCHEMA {
            return Err(ProviderAdapterError::new(
                "Gemini continuation input schema is unsupported",
            ));
        }
        Ok(input)
    }

    pub(crate) fn max_output_tokens(&self) -> Option<u64> {
        serde_json::from_str::<Value>(&self.body)
            .ok()?
            .get("generationConfig")?
            .get("maxOutputTokens")?
            .as_u64()
    }

    pub(crate) fn request_with_token(&self, token: &str) -> Result<Vec<u8>, ProviderAdapterError> {
        let mut body = self.body.as_bytes().to_vec();
        if body.pop() != Some(b'}') {
            return Err(ProviderAdapterError::new(
                "Gemini continuation original request is invalid",
            ));
        }
        body.extend_from_slice(b",\"continuationToken\":");
        serde_json::to_writer(&mut body, token).map_err(|_| {
            ProviderAdapterError::new("Gemini continuation token cannot be encoded")
        })?;
        body.push(b'}');
        if body.len() > MAX_NATIVE_REQUEST_BYTES {
            return Err(ProviderAdapterError::new(
                "Gemini continuation request exceeds the byte limit",
            ));
        }
        Ok(body)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeminiCheckpoint {
    schema: String,
    pub(crate) parts: Vec<Value>,
    pub(crate) response_id: String,
    pub(crate) candidate_index: u64,
    pub(crate) token: String,
    pub(crate) output_tokens: u64,
}

impl GeminiCheckpoint {
    pub(crate) fn new(
        parts: Vec<Value>,
        response_id: String,
        candidate_index: u64,
        token: String,
        output_tokens: u64,
    ) -> Self {
        Self {
            schema: CHECKPOINT_SCHEMA.to_owned(),
            parts,
            response_id,
            candidate_index,
            token,
            output_tokens,
        }
    }

    pub(crate) fn into_opaque(
        self,
    ) -> Result<ProviderContinuationCheckpoint, ProviderAdapterError> {
        let value = serde_json::to_string(&self).map_err(|_| {
            ProviderAdapterError::new("Gemini continuation checkpoint cannot be encoded")
        })?;
        ProviderContinuationCheckpoint::new(value).map_err(|_| {
            ProviderAdapterError::new("Gemini continuation checkpoint exceeds the byte limit")
        })
    }

    pub(crate) fn decode(
        value: &ProviderContinuationCheckpoint,
    ) -> Result<Self, ProviderAdapterError> {
        let checkpoint: Self = serde_json::from_str(value.as_str())
            .map_err(|_| ProviderAdapterError::new("Gemini continuation checkpoint is invalid"))?;
        if checkpoint.schema != CHECKPOINT_SCHEMA {
            return Err(ProviderAdapterError::new(
                "Gemini continuation checkpoint schema is unsupported",
            ));
        }
        Ok(checkpoint)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ContinuationCarrier {
    schema: String,
    #[serde(rename = "attemptId")]
    attempt_id: String,
    parts: Vec<Value>,
    #[serde(rename = "toolCalls")]
    tool_calls: Vec<ContinuationBinding>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContinuationBinding {
    #[serde(rename = "partIndex")]
    pub(crate) part_index: usize,
    #[serde(rename = "canonicalId")]
    pub(crate) canonical_id: String,
    #[serde(rename = "canonicalName")]
    pub(crate) canonical_name: String,
}

pub(crate) struct ReplayCall {
    pub(crate) attempt_id: String,
    pub(crate) canonical_id: String,
    pub(crate) canonical_name: String,
    pub(crate) arguments: Value,
    pub(crate) wire_name: String,
    pub(crate) wire_id: Option<String>,
    pub(crate) model_seen: bool,
    pub(crate) outcome_seen: bool,
    pub(crate) response_pending: Option<Value>,
}

pub(crate) struct DecodedContinuation {
    pub(crate) parts: Vec<Value>,
    pub(crate) visible_text: String,
    pub(crate) calls: Vec<ReplayCall>,
}

pub(crate) fn encode_continuation(
    attempt_id: &ModelAttemptId,
    parts: Vec<Value>,
    bindings: Vec<ContinuationBinding>,
) -> Result<AssistantContinuation, ProviderAdapterError> {
    serde_json::to_string(&ContinuationCarrier {
        schema: CONTINUATION_SCHEMA.to_owned(),
        attempt_id: attempt_id.as_str().to_owned(),
        parts,
        tool_calls: bindings,
    })
    .map(AssistantContinuation::new)
    .map_err(|_| ProviderAdapterError::new("Gemini native continuation cannot be encoded"))
}

pub(crate) fn decode_continuation(
    value: &str,
) -> Result<DecodedContinuation, ProviderAdapterError> {
    let carrier = serde_json::from_str::<ContinuationCarrier>(value)
        .map_err(|_| ProviderAdapterError::new("Gemini native continuation carrier is invalid"))?;
    if carrier.schema != CONTINUATION_SCHEMA {
        return Err(ProviderAdapterError::new(
            "Gemini native continuation schema is unsupported",
        ));
    }
    assert!(
        !carrier.attempt_id.is_empty(),
        "Gemini continuation carrier must have an attempt identity"
    );
    assert!(
        !carrier.parts.is_empty(),
        "Gemini continuation carrier must have native parts"
    );

    let mut visible_text = String::new();
    let mut raw_calls = Vec::new();
    for (part_index, part) in carrier.parts.iter().enumerate() {
        let part = part
            .as_object()
            .expect("Gemini continuation parts originate from ingress validation");
        let thought = part
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !thought && let Some(text) = part.get("text").and_then(Value::as_str) {
            visible_text.push_str(text);
        }
        if let Some(call) = part.get("functionCall") {
            let call = call
                .as_object()
                .expect("Gemini functionCall parts originate from ingress validation");
            let wire_name = call
                .get("name")
                .and_then(Value::as_str)
                .expect("Gemini functionCall name originates from ingress validation")
                .to_owned();
            let wire_id = call.get("id").map(|value| {
                value
                    .as_str()
                    .expect("Gemini functionCall id originates from ingress validation")
                    .to_owned()
            });
            let arguments = call.get("args").cloned().unwrap_or_else(|| json!({}));
            raw_calls.push((part_index, wire_name, wire_id, arguments));
        }
    }

    let mut calls = Vec::with_capacity(carrier.tool_calls.len());
    let mut bound_indices = HashSet::new();
    let function_call_indices = raw_calls
        .iter()
        .map(|(part_index, ..)| *part_index)
        .collect::<HashSet<_>>();
    for binding in carrier.tool_calls {
        let part_index = binding.part_index;
        if !function_call_indices.contains(&part_index) || !bound_indices.insert(part_index) {
            return Err(ProviderAdapterError::new(
                "Gemini native continuation tool binding does not identify a unique call part",
            ));
        }
        assert!(
            !binding.canonical_id.is_empty() && !binding.canonical_name.is_empty(),
            "Gemini continuation bindings originate from canonical Tool identities"
        );
        let (_, wire_name, wire_id, arguments) = raw_calls
            .iter()
            .find(|(index, ..)| *index == part_index)
            .ok_or_else(|| {
                ProviderAdapterError::new("Gemini native continuation function call is invalid")
            })?;
        if calls
            .iter()
            .any(|call: &ReplayCall| call.canonical_id == binding.canonical_id)
        {
            return Err(ProviderAdapterError::new(
                "Gemini native continuation duplicates a canonical Tool identity",
            ));
        }
        calls.push(ReplayCall {
            attempt_id: carrier.attempt_id.clone(),
            canonical_id: binding.canonical_id,
            canonical_name: binding.canonical_name,
            arguments: arguments.clone(),
            wire_name: wire_name.clone(),
            wire_id: wire_id.clone(),
            model_seen: false,
            outcome_seen: false,
            response_pending: None,
        });
    }
    if bound_indices != function_call_indices {
        return Err(ProviderAdapterError::new(
            "Gemini native continuation has an unbound function call part",
        ));
    }
    Ok(DecodedContinuation {
        parts: carrier.parts,
        visible_text,
        calls,
    })
}
