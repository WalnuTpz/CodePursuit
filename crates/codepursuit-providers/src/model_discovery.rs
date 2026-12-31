use crate::transport::HttpTransportError;
use codepursuit_core::ProviderTargetV1;
use serde_json::{Map, Value};

const MAX_MODEL_ID_BYTES: usize = 512;
const MAX_MODEL_NAME_BYTES: usize = 512;

/// A model returned by a connected Provider model-list endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableModel {
    pub id: String,
    pub name: Option<String>,
    /// Provider-reported total context limit, when the catalog defines one.
    pub context_tokens: Option<u64>,
    /// Provider-reported maximum input limit, when the catalog defines one.
    pub input_tokens: Option<u64>,
    /// Provider-reported maximum output limit, when the catalog defines one.
    pub output_tokens: Option<u64>,
    /// Anthropic effort tokens positively reported by this model's directory entry.
    ///
    /// An empty value means that this entry supplied no confirmed effort choices;
    /// it does not assert that the model rejects every explicit token.
    pub effort_tokens: Vec<String>,
    /// Anthropic Models API report for adaptive thinking, when explicitly boolean.
    pub anthropic_thinking_adaptive: Option<bool>,
    /// Anthropic Models API report for enabled thinking, when explicitly boolean.
    pub anthropic_thinking_enabled: Option<bool>,
    /// Anthropic Models API report for image input, when explicitly boolean.
    pub anthropic_image_input_supported: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelListProtocol {
    OpenAiCompatible,
    KimiOpenAiCompatible,
    Anthropic,
    Gemini,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ModelListPage {
    pub models: Vec<AvailableModel>,
    pub next_cursor: Option<String>,
}

pub(crate) fn protocol_for(
    target: &ProviderTargetV1,
) -> Result<ModelListProtocol, HttpTransportError> {
    match (target.provider_kind().as_str(), target.api_surface().name()) {
        ("openai", "responses")
        | ("deepseek", "responses" | "chat_completions")
        | ("zai" | "custom", "chat_completions") => Ok(ModelListProtocol::OpenAiCompatible),
        ("kimi", "chat_completions") => Ok(ModelListProtocol::KimiOpenAiCompatible),
        ("anthropic", "messages") => Ok(ModelListProtocol::Anthropic),
        ("gemini", "generate_content") => Ok(ModelListProtocol::Gemini),
        _ => Err(HttpTransportError::UnsupportedSurface),
    }
}

pub(crate) fn parse_page(
    protocol: ModelListProtocol,
    body: &[u8],
) -> Result<ModelListPage, HttpTransportError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| HttpTransportError::InvalidModelListResponse)?;
    let object = value
        .as_object()
        .ok_or(HttpTransportError::InvalidModelListResponse)?;
    match protocol {
        ModelListProtocol::OpenAiCompatible => parse_openai_compatible(object, false),
        ModelListProtocol::KimiOpenAiCompatible => parse_openai_compatible(object, true),
        ModelListProtocol::Anthropic => parse_anthropic(object),
        ModelListProtocol::Gemini => parse_gemini(object),
    }
}

fn parse_openai_compatible(
    object: &Map<String, Value>,
    include_context_length: bool,
) -> Result<ModelListPage, HttpTransportError> {
    let models = model_array(object, "data")?
        .iter()
        .map(|value| {
            let mut model = model_from_object(value, "id", ["name", "display_name"])?;
            // Kimi's OpenAI-compatible catalog documents context_length. The
            // other OpenAI-compatible surfaces do not share that contract.
            if include_context_length {
                model.context_tokens =
                    optional_positive_u64(object_for_model(value)?, "context_length")?;
            }
            Ok(model)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ModelListPage {
        models,
        next_cursor: None,
    })
}

fn parse_anthropic(object: &Map<String, Value>) -> Result<ModelListPage, HttpTransportError> {
    let models = model_array(object, "data")?
        .iter()
        .map(|value| {
            let mut model = model_from_object(value, "id", ["display_name"])?;
            let model_object = object_for_model(value)?;
            model.input_tokens = optional_positive_u64(model_object, "max_input_tokens")?;
            model.output_tokens = optional_positive_u64(model_object, "max_tokens")?;
            model.effort_tokens = anthropic_effort_tokens(model_object);
            let (adaptive, enabled) = anthropic_thinking_support(model_object);
            model.anthropic_thinking_adaptive = adaptive;
            model.anthropic_thinking_enabled = enabled;
            model.anthropic_image_input_supported = anthropic_image_input_support(model_object);
            Ok(model)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = object
        .get("has_more")
        .and_then(Value::as_bool)
        .ok_or(HttpTransportError::InvalidModelListResponse)?;
    let next_cursor = if has_more {
        Some(required_string(object, "last_id", MAX_MODEL_ID_BYTES)?)
    } else {
        None
    };
    Ok(ModelListPage {
        models,
        next_cursor,
    })
}

fn anthropic_effort_tokens(object: &Map<String, Value>) -> Vec<String> {
    let Some(capabilities) = object.get("capabilities").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(effort) = capabilities.get("effort").and_then(Value::as_object) else {
        return Vec::new();
    };
    if effort.get("supported").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }

    let mut tokens = effort
        .iter()
        .filter_map(|(token, capability)| {
            (token != "supported")
                .then_some(capability)
                .and_then(Value::as_object)
                .and_then(|capability| capability.get("supported"))
                .and_then(Value::as_bool)
                .filter(|supported| *supported)
                .and_then(|_| crate::NativeReasoningEffort::new(token.clone()).ok())
                .map(|token| token.as_str().to_owned())
        })
        .collect::<Vec<_>>();
    tokens.sort_unstable();
    tokens.dedup();
    tokens
}

fn anthropic_thinking_support(object: &Map<String, Value>) -> (Option<bool>, Option<bool>) {
    let Some(thinking) = object
        .get("capabilities")
        .and_then(Value::as_object)
        .and_then(|capabilities| capabilities.get("thinking"))
        .and_then(Value::as_object)
    else {
        return (None, None);
    };
    match thinking.get("supported").and_then(Value::as_bool) {
        Some(false) => (Some(false), Some(false)),
        Some(true) => {
            let Some(types) = thinking.get("types").and_then(Value::as_object) else {
                return (None, None);
            };
            (
                types
                    .get("adaptive")
                    .and_then(Value::as_object)
                    .and_then(|mode| mode.get("supported"))
                    .and_then(Value::as_bool),
                types
                    .get("enabled")
                    .and_then(Value::as_object)
                    .and_then(|mode| mode.get("supported"))
                    .and_then(Value::as_bool),
            )
        }
        None => (None, None),
    }
}

fn anthropic_image_input_support(object: &Map<String, Value>) -> Option<bool> {
    object
        .get("capabilities")
        .and_then(Value::as_object)
        .and_then(|capabilities| capabilities.get("image_input"))
        .and_then(Value::as_object)
        .and_then(|image_input| image_input.get("supported"))
        .and_then(Value::as_bool)
}

fn parse_gemini(object: &Map<String, Value>) -> Result<ModelListPage, HttpTransportError> {
    let models = model_array(object, "models")?
        .iter()
        .map(gemini_model)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    let next_cursor = match object.get("nextPageToken") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let token = value
                .as_str()
                .ok_or(HttpTransportError::InvalidModelListResponse)?;
            if token.is_empty() {
                None
            } else if token.len() > MAX_MODEL_ID_BYTES {
                return Err(HttpTransportError::InvalidModelListResponse);
            } else {
                Some(token.to_owned())
            }
        }
    };
    Ok(ModelListPage {
        models,
        next_cursor,
    })
}

fn gemini_model(value: &Value) -> Result<Option<AvailableModel>, HttpTransportError> {
    let object = object_for_model(value)?;
    if let Some(methods) = object.get("supportedGenerationMethods") {
        let methods = methods
            .as_array()
            .ok_or(HttpTransportError::InvalidModelListResponse)?;
        if !methods
            .iter()
            .any(|method| method.as_str() == Some("generateContent"))
        {
            return Ok(None);
        }
    }
    let mut model = model_from_object(value, "name", ["displayName"])?;
    model.input_tokens = optional_positive_u64(object, "inputTokenLimit")?;
    model.output_tokens = optional_positive_u64(object, "outputTokenLimit")?;
    Ok(Some(model))
}

fn object_for_model(value: &Value) -> Result<&Map<String, Value>, HttpTransportError> {
    value
        .as_object()
        .ok_or(HttpTransportError::InvalidModelListResponse)
}

fn optional_positive_u64(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, HttpTransportError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|value| *value > 0)
            .map(Some)
            .ok_or(HttpTransportError::InvalidModelListResponse),
    }
}

fn model_array<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a Vec<Value>, HttpTransportError> {
    object
        .get(key)
        .and_then(Value::as_array)
        .ok_or(HttpTransportError::InvalidModelListResponse)
}

fn model_from_object<const N: usize>(
    value: &Value,
    id_key: &str,
    name_keys: [&str; N],
) -> Result<AvailableModel, HttpTransportError> {
    let object = value
        .as_object()
        .ok_or(HttpTransportError::InvalidModelListResponse)?;
    let id = required_string(object, id_key, MAX_MODEL_ID_BYTES)?;
    if id.trim() != id {
        return Err(HttpTransportError::InvalidModelListResponse);
    }
    let mut name = None;
    for key in name_keys {
        if let Some(value) = object.get(key) {
            if value.is_null() {
                continue;
            }
            let candidate = value
                .as_str()
                .ok_or(HttpTransportError::InvalidModelListResponse)?;
            if !candidate.trim().is_empty() {
                if candidate.len() > MAX_MODEL_NAME_BYTES {
                    return Err(HttpTransportError::InvalidModelListResponse);
                }
                name = Some(candidate.to_owned());
                break;
            }
        }
    }
    Ok(AvailableModel {
        id,
        name,
        context_tokens: None,
        input_tokens: None,
        output_tokens: None,
        effort_tokens: Vec::new(),
        anthropic_thinking_adaptive: None,
        anthropic_thinking_enabled: None,
        anthropic_image_input_supported: None,
    })
}

fn required_string(
    object: &Map<String, Value>,
    key: &str,
    max_bytes: usize,
) -> Result<String, HttpTransportError> {
    let value = object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .filter(|value| value.len() <= max_bytes)
        .ok_or(HttpTransportError::InvalidModelListResponse)?;
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_model_id_with_edge_whitespace() {
        assert!(
            parse_page(
                ModelListProtocol::OpenAiCompatible,
                br#"{"data":[{"id":" B "}]}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn parses_provider_native_model_shapes_without_capability_inference() {
        let openai = parse_page(
            ModelListProtocol::OpenAiCompatible,
            br#"{"data":[{"id":"gpt-live","owned_by":"openai"}]}"#,
        )
        .unwrap();
        assert_eq!(
            openai.models,
            vec![AvailableModel {
                id: "gpt-live".to_owned(),
                name: None,
                context_tokens: None,
                input_tokens: None,
                output_tokens: None,
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            }]
        );

        let anthropic = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-live","display_name":"Claude Live"}],"has_more":true,"last_id":"claude-live"}"#,
        )
        .unwrap();
        assert_eq!(
            anthropic,
            ModelListPage {
                models: vec![AvailableModel {
                    id: "claude-live".to_owned(),
                    name: Some("Claude Live".to_owned()),
                    context_tokens: None,
                    input_tokens: None,
                    output_tokens: None,
                    effort_tokens: Vec::new(),
                    anthropic_thinking_adaptive: None,
                    anthropic_thinking_enabled: None,
                    anthropic_image_input_supported: None,
                }],
                next_cursor: Some("claude-live".to_owned()),
            }
        );

        let gemini = parse_page(
            ModelListProtocol::Gemini,
            br#"{"models":[{"name":"models/gemini-live","displayName":"Gemini Live","thinking":true,"supportedGenerationMethods":["generateContent"]},{"name":"models/embedding-only","supportedGenerationMethods":["embedContent"]}],"nextPageToken":"next"}"#,
        )
        .unwrap();
        assert_eq!(
            gemini,
            ModelListPage {
                models: vec![AvailableModel {
                    id: "models/gemini-live".to_owned(),
                    name: Some("Gemini Live".to_owned()),
                    context_tokens: None,
                    input_tokens: None,
                    output_tokens: None,
                    effort_tokens: Vec::new(),
                    anthropic_thinking_adaptive: None,
                    anthropic_thinking_enabled: None,
                    anthropic_image_input_supported: None,
                }],
                next_cursor: Some("next".to_owned()),
            }
        );
    }

    #[test]
    fn parses_kimi_context_limit_from_its_openai_compatible_catalog() {
        let page = parse_page(
            ModelListProtocol::KimiOpenAiCompatible,
            br#"{"data":[{"id":"kimi-k2","context_length":262144,"max_tokens":8192}]}"#,
        )
        .unwrap();

        assert_eq!(page.models[0].context_tokens, Some(262144));
        assert_eq!(page.models[0].input_tokens, None);
        assert_eq!(page.models[0].output_tokens, None);
    }

    #[test]
    fn parses_anthropic_and_gemini_limits_with_their_native_names() {
        let anthropic = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-live","max_input_tokens":200000,"max_tokens":8192}],"has_more":false}"#,
        )
        .unwrap();
        assert_eq!(anthropic.models[0].context_tokens, None);
        assert_eq!(anthropic.models[0].input_tokens, Some(200000));
        assert_eq!(anthropic.models[0].output_tokens, Some(8192));

        let gemini = parse_page(
            ModelListProtocol::Gemini,
            br#"{"models":[{"name":"models/gemini-live","inputTokenLimit":1048576,"outputTokenLimit":65536}]}"#,
        )
        .unwrap();
        assert_eq!(gemini.models[0].context_tokens, None);
        assert_eq!(gemini.models[0].input_tokens, Some(1048576));
        assert_eq!(gemini.models[0].output_tokens, Some(65536));
    }

    #[test]
    fn reports_only_positive_anthropic_effort_capabilities() {
        let page = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-effort","capabilities":{"effort":{"supported":true,"low":{"supported":true},"medium":{"supported":false},"high":{"supported":true},"xhigh":null,"max":{"supported":"yes"},"future_level":{"supported":true}}}}],"has_more":false}"#,
        )
        .unwrap();

        assert_eq!(
            page.models[0].effort_tokens,
            vec!["future_level", "high", "low"]
        );
    }

    #[test]
    fn parses_anthropic_thinking_modes_as_independent_optional_booleans() {
        let page = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-modes","capabilities":{"thinking":{"supported":true,"types":{"adaptive":{"supported":true},"enabled":{"supported":false}}}}},{"id":"claude-thinking-disabled","capabilities":{"thinking":{"supported":false,"types":{"adaptive":{"supported":true},"enabled":{"supported":true}}}}},{"id":"claude-child-unknown","capabilities":{"thinking":{"supported":true,"types":{"adaptive":{"supported":true},"enabled":{"supported":"yes"}}}}} ],"has_more":false}"#,
        )
        .unwrap();

        assert_eq!(
            (
                page.models[0].anthropic_thinking_adaptive,
                page.models[0].anthropic_thinking_enabled
            ),
            (Some(true), Some(false))
        );
        assert_eq!(
            (
                page.models[1].anthropic_thinking_adaptive,
                page.models[1].anthropic_thinking_enabled
            ),
            (Some(false), Some(false))
        );
        assert_eq!(
            (
                page.models[2].anthropic_thinking_adaptive,
                page.models[2].anthropic_thinking_enabled
            ),
            (Some(true), None)
        );
    }

    #[test]
    fn missing_null_or_malformed_thinking_capability_stays_unknown() {
        for thinking in [
            None,
            Some("null"),
            Some("\"malformed\""),
            Some("{}"),
            Some("{\"supported\":null}"),
            Some("{\"supported\":\"yes\"}"),
            Some("{\"supported\":true,\"types\":null}"),
        ] {
            let capability = thinking.map_or_else(
                || "".to_owned(),
                |thinking| format!(",\"thinking\":{thinking}"),
            );
            let body = format!(
                r#"{{"data":[{{"id":"claude-unknown","capabilities":{{{}}}}}],"has_more":false}}"#,
                capability.trim_start_matches(',')
            );
            let page = parse_page(ModelListProtocol::Anthropic, body.as_bytes()).unwrap();
            assert_eq!(
                (
                    page.models[0].anthropic_thinking_adaptive,
                    page.models[0].anthropic_thinking_enabled
                ),
                (None, None),
                "thinking capability input: {thinking:?}"
            );
        }

        let page = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-child-missing","capabilities":{"thinking":{"supported":true,"types":{"adaptive":{"supported":true}}}}}],"has_more":false}"#,
        )
        .unwrap();
        assert_eq!(page.models[0].anthropic_thinking_adaptive, Some(true));
        assert_eq!(page.models[0].anthropic_thinking_enabled, None);
    }

    #[test]
    fn anthropic_image_input_is_an_exact_optional_boolean_report() {
        let page = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-images-on","capabilities":{"image_input":{"supported":true}}},{"id":"claude-images-off","capabilities":{"image_input":{"supported":false}}},{"id":"claude-images-string","capabilities":{"image_input":{"supported":"yes"}}},{"id":"claude-images-number","capabilities":{"image_input":{"supported":1}}},{"id":"claude-images-null","capabilities":{"image_input":null}},{"id":"claude-images-malformed","capabilities":{"image_input":"yes"}},{"id":"claude-images-missing","capabilities":{}}],"has_more":false}"#,
        )
        .unwrap();

        assert_eq!(
            page.models
                .iter()
                .map(|model| model.anthropic_image_input_supported)
                .collect::<Vec<_>>(),
            [Some(true), Some(false), None, None, None, None, None]
        );

        let page = parse_page(
            ModelListProtocol::OpenAiCompatible,
            br#"{"data":[{"id":"gpt-live","capabilities":{"image_input":{"supported":true}}}]}"#,
        )
        .unwrap();
        assert_eq!(page.models[0].anthropic_image_input_supported, None);
    }

    #[test]
    fn malformed_or_negative_anthropic_effort_metadata_stays_unknown() {
        for capabilities in [
            r#"{"effort":{"supported":false,"low":{"supported":true}}}"#,
            r#"{"effort":{"supported":null,"low":{"supported":true}}}"#,
            r#"{"effort":{"supported":true,"low":true}}"#,
            r#"{"effort":"malformed"}"#,
        ] {
            let body = format!(
                r#"{{"data":[{{"id":"claude-unknown","capabilities":{capabilities}}}],"has_more":false}}"#
            );
            let page = parse_page(ModelListProtocol::Anthropic, body.as_bytes()).unwrap();
            assert!(page.models[0].effort_tokens.is_empty());
        }

        let page = parse_page(
            ModelListProtocol::Anthropic,
            br#"{"data":[{"id":"claude-no-capability","capabilities":null}],"has_more":false}"#,
        )
        .unwrap();
        assert!(page.models[0].effort_tokens.is_empty());
    }

    #[test]
    fn null_limits_are_unknown_and_invalid_known_limits_reject_the_page() {
        let kimi = parse_page(
            ModelListProtocol::KimiOpenAiCompatible,
            br#"{"data":[{"id":"kimi-live","context_length":null}]}"#,
        )
        .unwrap();
        assert_eq!(kimi.models[0].context_tokens, None);

        for body in [
            br#"{"data":[{"id":"kimi-live","context_length":0}]}"#.as_slice(),
            br#"{"data":[{"id":"kimi-live","context_length":-1}]}"#.as_slice(),
            br#"{"data":[{"id":"kimi-live","context_length":1.5}]}"#.as_slice(),
            br#"{"data":[{"id":"kimi-live","context_length":"262144"}]}"#.as_slice(),
            br#"{"data":[{"id":"kimi-live","context_length":18446744073709551616}]}"#.as_slice(),
        ] {
            assert_eq!(
                parse_page(ModelListProtocol::KimiOpenAiCompatible, body),
                Err(HttpTransportError::InvalidModelListResponse)
            );
        }

        assert_eq!(
            parse_page(
                ModelListProtocol::Anthropic,
                br#"{"data":[{"id":"claude-live","max_tokens":0}],"has_more":false}"#,
            ),
            Err(HttpTransportError::InvalidModelListResponse)
        );
        assert_eq!(
            parse_page(
                ModelListProtocol::Gemini,
                br#"{"models":[{"name":"models/gemini-live","inputTokenLimit":-1}]}"#,
            ),
            Err(HttpTransportError::InvalidModelListResponse)
        );
    }

    #[test]
    fn context_length_is_unknown_extra_data_for_other_openai_compatible_surfaces() {
        let custom = parse_page(
            ModelListProtocol::OpenAiCompatible,
            br#"{"data":[{"id":"custom-live","context_length":"not-a-limit"}]}"#,
        )
        .unwrap();
        assert_eq!(custom.models[0].context_tokens, None);
    }

    #[test]
    fn rejects_malformed_pages_and_incomplete_anthropic_pagination() {
        for body in [
            br#"{}"#.as_slice(),
            br#"{"object":"list","data":[{"id":3}]}"#.as_slice(),
            br#"{"models":[{"displayName":"missing-id"}]}"#.as_slice(),
        ] {
            assert_eq!(
                parse_page(ModelListProtocol::OpenAiCompatible, body),
                Err(HttpTransportError::InvalidModelListResponse)
            );
        }
        assert_eq!(
            parse_page(
                ModelListProtocol::Anthropic,
                br#"{"data":[],"has_more":true}"#,
            ),
            Err(HttpTransportError::InvalidModelListResponse)
        );
    }
}
