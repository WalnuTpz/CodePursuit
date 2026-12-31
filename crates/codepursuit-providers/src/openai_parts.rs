use crate::common::ProviderAdapterError;
use codepursuit_core::AssistantContinuation;
use codepursuit_protocol::AssistantItemId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const CONTINUATION_SCHEMA: &str = "skein.openai.responses.output.v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ContinuationCarrier {
    schema: String,
    #[serde(rename = "attemptId")]
    attempt_id: String,
    #[serde(rename = "assistantItemId")]
    assistant_item_id: String,
    output: Vec<Value>,
}

pub(crate) struct DecodedContinuation {
    pub(crate) attempt_id: String,
    pub(crate) assistant_item_id: String,
    pub(crate) output: Vec<Value>,
    pub(crate) messages: Vec<DecodedMessage>,
    pub(crate) function_calls: Vec<DecodedFunctionCall>,
}

pub(crate) struct DecodedMessage {
    pub(crate) assistant_item_id: String,
    pub(crate) text: String,
}

pub(crate) struct DecodedFunctionCall {
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

pub(crate) fn encode_continuation(
    attempt_id: &str,
    assistant_item_id: &AssistantItemId,
    output: Vec<Value>,
) -> Result<AssistantContinuation, ProviderAdapterError> {
    serde_json::to_string(&ContinuationCarrier {
        schema: CONTINUATION_SCHEMA.to_owned(),
        attempt_id: attempt_id.to_owned(),
        assistant_item_id: assistant_item_id.as_str().to_owned(),
        output,
    })
    .map(AssistantContinuation::new)
    .map_err(|_| ProviderAdapterError::new("OpenAI native continuation cannot be encoded"))
}

pub(crate) fn decode_continuation(
    value: &str,
) -> Result<DecodedContinuation, ProviderAdapterError> {
    let carrier = serde_json::from_str::<ContinuationCarrier>(value)
        .map_err(|_| ProviderAdapterError::new("OpenAI native continuation carrier is invalid"))?;
    if carrier.schema != CONTINUATION_SCHEMA {
        return Err(ProviderAdapterError::new(
            "OpenAI native continuation schema is unsupported",
        ));
    }
    assert!(
        !carrier.attempt_id.is_empty()
            && !carrier.assistant_item_id.is_empty()
            && !carrier.output.is_empty(),
        "validated OpenAI native continuation carrier has empty identity or output"
    );

    let mut messages = Vec::new();
    let mut function_calls = Vec::new();
    for item in &carrier.output {
        let item_type = item["type"]
            .as_str()
            .expect("validated OpenAI native output item has a type");
        match item_type {
            "message" => {
                let assistant_item_id = item["id"]
                    .as_str()
                    .expect("validated OpenAI native message has an identity");
                let content = item["content"]
                    .as_array()
                    .expect("validated OpenAI native message has content");
                let mut text = String::new();
                for part in content {
                    assert_eq!(
                        part["type"].as_str(),
                        Some("output_text"),
                        "validated OpenAI message content is output text"
                    );
                    text.push_str(
                        part["text"]
                            .as_str()
                            .expect("validated OpenAI output text has text"),
                    );
                }
                messages.push(DecodedMessage {
                    assistant_item_id: assistant_item_id.to_owned(),
                    text,
                });
            }
            "function_call" => {
                let call_id = item["call_id"]
                    .as_str()
                    .expect("validated OpenAI function call has an identity");
                let name = item["name"]
                    .as_str()
                    .expect("validated OpenAI function call has a name");
                let arguments = item["arguments"]
                    .as_str()
                    .expect("validated OpenAI function call has arguments");
                function_calls.push(DecodedFunctionCall {
                    call_id: call_id.to_owned(),
                    name: name.to_owned(),
                    arguments: arguments.to_owned(),
                });
            }
            "reasoning" => {}
            _ => unreachable!("validated OpenAI native output item type is supported"),
        }
    }

    Ok(DecodedContinuation {
        attempt_id: carrier.attempt_id,
        assistant_item_id: carrier.assistant_item_id,
        output: carrier.output,
        messages,
        function_calls,
    })
}

pub(crate) fn output_to_input_item(output: &Value) -> Value {
    let mut input = output.clone();
    input
        .as_object_mut()
        .expect("validated OpenAI native output item is an object")
        .remove("created_by");
    input
}
