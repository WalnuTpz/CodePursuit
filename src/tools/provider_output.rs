use super::{
    BuiltinToolError, BuiltinToolExecution, DEFAULT_PROVIDER_OUTPUT_READ_BYTES,
    MAX_PROVIDER_OUTPUT_READ_BYTES, MIN_PROVIDER_OUTPUT_READ_BYTES, PROVIDER_OUTPUT_READ_OPERATION,
    parse_arguments, serialize_arguments,
};
use codepursuit_core::{
    PROVIDER_OUTPUT_PAGE_SEPARATOR as PAGE_SEPARATOR, ProviderOutputPageHeader,
    encode_provider_output_page_header,
};
use codepursuit_protocol::{
    AssistantItemId, EffectOutcome, MAX_TOOL_RESULT_BYTES, ModelAttemptId, ToolResult,
    ToolResultInjectionBoundary, ToolResultSensitivity,
};
use codepursuit_storage::{ProviderOutputPage, ToolOutputStore};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Arguments {
    attempt_id: ModelAttemptId,
    assistant_item_id: AssistantItemId,
    byte_offset: u64,
    byte_count: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArgumentsWire {
    attempt_id: String,
    assistant_item_id: String,
    #[serde(default)]
    byte_offset: u64,
    #[serde(default = "default_byte_count")]
    byte_count: u32,
}

fn default_byte_count() -> u32 {
    DEFAULT_PROVIDER_OUTPUT_READ_BYTES
}

pub(super) fn normalize(input: &str) -> Result<(String, Vec<String>, Arguments), BuiltinToolError> {
    let wire: ArgumentsWire = parse_arguments(input)?;
    let attempt_id = ModelAttemptId::new(wire.attempt_id.clone())
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    let assistant_item_id = AssistantItemId::new(wire.assistant_item_id.clone())
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    if !(MIN_PROVIDER_OUTPUT_READ_BYTES..=MAX_PROVIDER_OUTPUT_READ_BYTES).contains(&wire.byte_count)
    {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{PROVIDER_OUTPUT_READ_OPERATION} byte_count must be between {MIN_PROVIDER_OUTPUT_READ_BYTES} and {MAX_PROVIDER_OUTPUT_READ_BYTES}"
        )));
    }
    let resource = format!(
        "provider_output:{}",
        serialize_arguments(&[attempt_id.as_str(), assistant_item_id.as_str()])?
    );
    let arguments = Arguments {
        attempt_id,
        assistant_item_id,
        byte_offset: wire.byte_offset,
        byte_count: wire.byte_count,
    };
    Ok((serialize_arguments(&wire)?, vec![resource], arguments))
}

pub(super) fn execute_read(
    store: Option<&ToolOutputStore>,
    arguments: &Arguments,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let Some(store) = store else {
        return read_failure("unfinished provider output is unavailable in this runtime");
    };
    let page = match store.read_provider_output(
        &arguments.attempt_id,
        &arguments.assistant_item_id,
        arguments.byte_offset,
        arguments.byte_count,
    ) {
        Ok(page) => page,
        Err(error) => return read_failure(&error.to_string()),
    };
    let Some(content) = render_page(&page) else {
        return read_failure(
            "provider output metadata leaves no room for a page in the tool result",
        );
    };
    let result = ToolResult::text(
        content,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Applied,
        result,
    })
}

fn render_page(page: &ProviderOutputPage) -> Option<String> {
    let mut end = page.text.len();
    loop {
        let next_offset = page.offset + end as u64;
        let retained_eof = next_offset == page.retained_bytes;
        let header = encode_provider_output_page_header(&ProviderOutputPageHeader {
            source_session_id: &page.source_session_id,
            turn_id: &page.turn_id,
            attempt_id: &page.attempt_id,
            assistant_item_id: &page.assistant_item_id,
            terminal: &page.terminal,
            observed_bytes: page.observed_bytes,
            retained_bytes: page.retained_bytes,
            truncated: page.truncated,
            byte_offset: page.offset,
            returned_bytes: end,
            next_byte: (!retained_eof).then_some(next_offset),
            retained_eof,
        });
        let available = MAX_TOOL_RESULT_BYTES.checked_sub(header.len() + PAGE_SEPARATOR.len())?;
        if end <= available {
            if end == 0 && !page.text.is_empty() {
                return None;
            }
            let mut content = String::with_capacity(header.len() + PAGE_SEPARATOR.len() + end);
            content.push_str(&header);
            content.push_str(PAGE_SEPARATOR);
            content.push_str(&page.text[..end]);
            return Some(content);
        }
        end = available;
        while !page.text.is_char_boundary(end) {
            end -= 1;
        }
    }
}

fn read_failure(detail: &str) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let mut end = detail.len().min(8192);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    let bounded_detail = if end == detail.len() {
        detail.to_owned()
    } else {
        format!("{}… [detail truncated]", &detail[..end])
    };
    let content = serde_json::json!({
        "operation": PROVIDER_OUTPUT_READ_OPERATION,
        "error": "source_unavailable",
        "detail": bounded_detail,
    })
    .to_string();
    let result = ToolResult::text(
        content,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::ProviderTerminal;
    use codepursuit_protocol::{SessionId, TurnId};

    fn page(text: &str, offset: u64, retained_bytes: u64) -> ProviderOutputPage {
        ProviderOutputPage {
            source_session_id: SessionId::new("source-session").unwrap(),
            turn_id: TurnId::new("source-turn").unwrap(),
            attempt_id: ModelAttemptId::new("source-attempt").unwrap(),
            assistant_item_id: AssistantItemId::new("source-item").unwrap(),
            terminal: ProviderTerminal::abnormal_eof(),
            observed_bytes: retained_bytes + 9,
            retained_bytes,
            truncated: true,
            text: text.to_owned(),
            offset,
            next_offset: (offset + (text.len() as u64) < retained_bytes)
                .then_some(offset + text.len() as u64),
        }
    }

    #[test]
    fn normalizes_identity_defaults_and_range() {
        let (normalized, resources, _) = normalize(
            r#"{"attempt_id":"attempt\"one","assistant_item_id":"item","byte_offset":5}"#,
        )
        .unwrap();
        let wire: serde_json::Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(wire["attempt_id"], "attempt\"one");
        assert_eq!(wire["byte_offset"], 5);
        assert_eq!(wire["byte_count"], 4096);
        assert_eq!(resources.len(), 1);
        for (count, expected) in [(3, false), (4, true), (8192, true), (8193, false)] {
            let input = format!(
                "{{\"attempt_id\":\"a\",\"assistant_item_id\":\"b\",\"byte_count\":{count}}}"
            );
            assert_eq!(normalize(&input).is_ok(), expected);
        }
        assert!(normalize(r#"{"attempt_id":"a","assistant_item_id":""}"#).is_err());
        assert!(
            normalize(r#"{"attempt_id":"a","assistant_item_id":"b","session_id":"other"}"#)
                .is_err()
        );
    }

    #[test]
    fn page_preserves_original_identity_terminal_and_retained_eof() {
        let page = page("café ✓", 0, "café ✓".len() as u64);
        let content = render_page(&page).unwrap();
        let (header, body) = content.split_once(PAGE_SEPARATOR).unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["source_session_id"], "source-session");
        assert_eq!(header["turn_id"], "source-turn");
        assert_eq!(header["attempt_id"], "source-attempt");
        assert_eq!(header["assistant_item_id"], "source-item");
        assert_eq!(header["terminal"]["outcome"], "outcome_unknown");
        assert_eq!(header["terminal"]["cause"]["kind"], "abnormal_eof");
        assert_eq!(header["truncated"], true);
        assert_eq!(header["retained_eof"], true);
        assert!(header["next_byte"].is_null());
        assert_eq!(body, "café ✓");
    }

    #[test]
    fn page_respects_result_budget_with_escaped_identity_and_utf8() {
        let mut page = page(&"🙂".repeat(2048), 0, 8192);
        page.assistant_item_id = AssistantItemId::new("\u{1}".repeat(9700)).unwrap();
        let content = render_page(&page).unwrap();
        assert!(content.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = content.split_once(PAGE_SEPARATOR).unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["assistant_item_id"], page.assistant_item_id.as_str());
        assert_eq!(header["returned_bytes"], body.len());
        assert_eq!(header["next_byte"], body.len());
        assert_eq!(header["retained_eof"], false);
        assert!(!body.is_empty());
        assert!(page.text.starts_with(body));
    }

    #[test]
    fn page_at_source_budget_boundary_can_read_each_utf8_character() {
        let mut page = page("🙂🙂", 0, 8);
        page.source_session_id = SessionId::new("s".repeat(1000)).unwrap();
        let worst_header = encode_provider_output_page_header(&ProviderOutputPageHeader {
            source_session_id: &page.source_session_id,
            turn_id: &page.turn_id,
            attempt_id: &page.attempt_id,
            assistant_item_id: &page.assistant_item_id,
            terminal: &page.terminal,
            observed_bytes: page.observed_bytes,
            retained_bytes: page.retained_bytes,
            truncated: page.truncated,
            byte_offset: page.retained_bytes,
            returned_bytes: page.retained_bytes as usize,
            next_byte: None,
            retained_eof: false,
        });
        let id_bytes = MAX_TOOL_RESULT_BYTES
            - (worst_header.len() - page.assistant_item_id.as_str().len())
            - PAGE_SEPARATOR.len()
            - "🙂".len();
        page.assistant_item_id = AssistantItemId::new("x".repeat(id_bytes)).unwrap();

        let first = render_page(&page).unwrap();
        assert!(first.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = first.split_once(PAGE_SEPARATOR).unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["assistant_item_id"], page.assistant_item_id.as_str());
        assert_eq!(header["next_byte"], 4);
        assert_eq!(header["retained_eof"], false);
        assert_eq!(body, "🙂");

        page.offset = 4;
        page.text = "🙂".to_owned();
        page.next_offset = None;
        let last = render_page(&page).unwrap();
        assert!(last.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = last.split_once(PAGE_SEPARATOR).unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert!(header["next_byte"].is_null());
        assert_eq!(header["retained_eof"], true);
        assert_eq!(body, "🙂");
    }
}
