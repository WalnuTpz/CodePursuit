use super::{
    BuiltinToolError, BuiltinToolExecution, MCP_RESULT_READ_OPERATION, parse_arguments,
    serialize_arguments,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, MAX_TOOL_RESULT_BYTES, ModelAttemptId, ToolResult,
    ToolResultInjectionBoundary, ToolResultSensitivity,
};
use codepursuit_storage::{
    MAX_MCP_RESULT_READ_BYTES, MIN_MCP_RESULT_READ_BYTES, McpResultPage, ToolOutputStore,
};
use serde::{Deserialize, Serialize};

const PAGE_SEPARATOR: &str = "\n\n--- original untrusted MCP observation ---\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Arguments {
    attempt_id: ModelAttemptId,
    effect_id: EffectId,
    byte_offset: u64,
    byte_count: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArgumentsWire {
    attempt_id: String,
    effect_id: String,
    #[serde(default)]
    byte_offset: u64,
    #[serde(default = "default_byte_count")]
    byte_count: u32,
}

fn default_byte_count() -> u32 {
    MAX_MCP_RESULT_READ_BYTES
}

pub(super) fn normalize(input: &str) -> Result<(String, Vec<String>, Arguments), BuiltinToolError> {
    let wire: ArgumentsWire = parse_arguments(input)?;
    let attempt_id = ModelAttemptId::new(wire.attempt_id.clone())
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    let effect_id = EffectId::new(wire.effect_id.clone())
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    if !(MIN_MCP_RESULT_READ_BYTES..=MAX_MCP_RESULT_READ_BYTES).contains(&wire.byte_count) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{MCP_RESULT_READ_OPERATION} byte_count must be between {MIN_MCP_RESULT_READ_BYTES} and {MAX_MCP_RESULT_READ_BYTES}"
        )));
    }
    let resource = format!(
        "mcp_result:{}",
        serialize_arguments(&[attempt_id.as_str(), effect_id.as_str()])?
    );
    let arguments = Arguments {
        attempt_id,
        effect_id,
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
        return read_failure(
            "retained MCP results are unavailable in this runtime",
            ToolResultSensitivity::Workspace,
        );
    };
    let page = match store.read_mcp_result(
        &arguments.attempt_id,
        &arguments.effect_id,
        arguments.byte_offset,
        arguments.byte_count,
    ) {
        Ok(page) => page,
        Err(error) => return read_failure(&error.to_string(), ToolResultSensitivity::Workspace),
    };
    let Some(content) = render_page(arguments, &page) else {
        return read_failure(
            "MCP result metadata leaves no room for a page in the tool result",
            page.sensitivity,
        );
    };
    let result = ToolResult::text(
        content,
        page.sensitivity,
        ToolResultInjectionBoundary::UntrustedExternal,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Applied,
        result,
    })
}

fn render_page(arguments: &Arguments, page: &McpResultPage) -> Option<String> {
    let mut end = page.text.len();
    loop {
        let next_offset = page.offset + end as u64;
        let eof = next_offset == page.reference.size_bytes;
        let header = serde_json::json!({
            "operation": MCP_RESULT_READ_OPERATION,
            "observation": "original_mcp_result",
            "source": page.reference.source,
            "representation": page.reference.source.representation,
            "content_version": format!("sha256:{}", page.reference.digest),
            "source_attempt_id": arguments.attempt_id.as_str(),
            "source_effect_id": arguments.effect_id.as_str(),
            "byte_offset": page.offset,
            "returned_bytes": end,
            "size_bytes": page.reference.size_bytes,
            "next_byte": (!eof).then_some(next_offset),
            "eof": eof,
        })
        .to_string();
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

fn read_failure(
    detail: &str,
    sensitivity: ToolResultSensitivity,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let mut end = detail.len().min(4096);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    let content = serde_json::json!({
        "operation": MCP_RESULT_READ_OPERATION,
        "error": "source_unavailable",
        "detail": &detail[..end],
    })
    .to_string();
    let result = ToolResult::text(
        content,
        sensitivity,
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
    use codepursuit_protocol::{McpResultMetadata, McpResultReference, McpResultRepresentation};

    fn page(text: String, offset: u64, size_bytes: u64) -> McpResultPage {
        McpResultPage {
            reference: McpResultReference {
                digest: "a".repeat(64),
                size_bytes,
                source: McpResultMetadata {
                    server_id: "server\"one".to_owned(),
                    tool_name: "native-tool".to_owned(),
                    resources: vec![format!("stdio:{}", "界".repeat(8_000))],
                    egress_destinations: vec![],
                    representation: McpResultRepresentation::StructuredJson,
                },
            },
            sensitivity: ToolResultSensitivity::Sensitive,
            next_offset: (offset + (text.len() as u64) < size_bytes)
                .then_some(offset + text.len() as u64),
            text,
            offset,
        }
    }

    #[test]
    fn normalizes_local_identity_and_checks_page_size() {
        let (normalized, resources, arguments) =
            normalize(r#"{"attempt_id":"attempt\"one","effect_id":"effect","byte_offset":5}"#)
                .unwrap();
        let wire: serde_json::Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(wire["byte_count"], MAX_MCP_RESULT_READ_BYTES);
        assert_eq!(arguments.byte_offset, 5);
        assert_eq!(resources.len(), 1);
        assert!(resources[0].starts_with("mcp_result:"));
        assert!(normalize(r#"{"attempt_id":"a","effect_id":"e","byte_count":3}"#).is_err());
        assert!(normalize(r#"{"attempt_id":"a","effect_id":"e","byte_count":49153}"#).is_err());
    }

    #[test]
    fn page_counts_escaped_metadata_and_preserves_utf8_source_identity() {
        let arguments = Arguments {
            attempt_id: ModelAttemptId::new(format!("attempt{}", "\u{1}".repeat(3_000))).unwrap(),
            effect_id: EffectId::new("effect\"two").unwrap(),
            byte_offset: 10,
            byte_count: MAX_MCP_RESULT_READ_BYTES,
        };
        let text = "界🙂".repeat(6_000);
        let page = page(text.clone(), 10, 100_000);
        let rendered = render_page(&arguments, &page).unwrap();
        assert!(rendered.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = rendered.split_once(PAGE_SEPARATOR).unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["source_attempt_id"], arguments.attempt_id.as_str());
        assert_eq!(header["source_effect_id"], arguments.effect_id.as_str());
        assert_eq!(header["source"]["server_id"], "server\"one");
        assert_eq!(header["representation"], "structured_json");
        assert_eq!(
            header["content_version"],
            format!("sha256:{}", "a".repeat(64))
        );
        assert_eq!(header["size_bytes"], 100_000);
        assert_eq!(header["byte_offset"], 10);
        assert_eq!(header["returned_bytes"], body.len());
        assert_eq!(header["next_byte"], 10 + body.len());
        assert_eq!(header["eof"], false);
        assert!(!body.is_empty());
        assert!(body.len() < text.len());
        assert!(text.starts_with(body));
    }

    #[test]
    fn page_reports_eof_and_rejects_metadata_that_cannot_fit() {
        let arguments = Arguments {
            attempt_id: ModelAttemptId::new("attempt").unwrap(),
            effect_id: EffectId::new("effect").unwrap(),
            byte_offset: 7,
            byte_count: MAX_MCP_RESULT_READ_BYTES,
        };
        let mut page = page("🙂".to_owned(), 7, 11);
        let rendered = render_page(&arguments, &page).unwrap();
        let (header, body) = rendered.split_once(PAGE_SEPARATOR).unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["eof"], true);
        assert_eq!(header["next_byte"], serde_json::Value::Null);
        assert_eq!(body, "🙂");
        page.reference.source.resources = vec!["x".repeat(MAX_TOOL_RESULT_BYTES)];
        assert!(render_page(&arguments, &page).is_none());
    }

    #[test]
    fn unavailable_store_returns_failed_local_read() {
        let (_, _, arguments) = normalize(r#"{"attempt_id":"a","effect_id":"e"}"#).unwrap();
        let result = execute_read(None, &arguments).unwrap();
        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert!(result.result.content().as_str().contains("unavailable"));
        assert_eq!(
            result.result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
    }
}
