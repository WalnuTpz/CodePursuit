use super::{
    BuiltinToolError, BuiltinToolExecution, WEB_READ_OPERATION, parse_arguments,
    serialize_arguments,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, MAX_TOOL_RESULT_BYTES, ModelAttemptId, ToolResult,
    ToolResultInjectionBoundary, ToolResultSensitivity, WebSourceMetadata, WebSourceReference,
    WebSourceRepresentation,
};
use codepursuit_storage::{
    MAX_WEB_SOURCE_READ_BYTES, MIN_WEB_SOURCE_READ_BYTES, ToolOutputStore, WebSourcePage,
};
use serde::{Deserialize, Serialize};

const PAGE_SEPARATOR: &str = "\n\n--- untrusted page text ---\n";

pub(crate) fn finish_fetch(
    fetched: crate::web_fetch::FetchCompletion,
    store: Option<&ToolOutputStore>,
    attempt_id: Option<&ModelAttemptId>,
    effect_id: &EffectId,
    select: Option<&[String]>,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let (content, reference) = match fetched.content {
        crate::web_fetch::FetchContent::Message(message) => (message, None),
        crate::web_fetch::FetchContent::Document(document) => {
            let (source_header, reference) =
                match retain_document(&document, store, attempt_id, effect_id) {
                    Ok((header, reference)) => (header, Some(reference)),
                    Err(detail) => (
                        format!(
                            "source_available: false\nsource_error: {}\n",
                            serde_json::to_string(&bounded_detail(&detail))
                                .expect("source errors serialize as JSON strings")
                        ),
                        None,
                    ),
                };
            (
                document.render_preview(select, &source_header, reference.is_some())?,
                reference,
            )
        }
    };
    let result = ToolResult::text(
        content,
        ToolResultSensitivity::Public,
        ToolResultInjectionBoundary::UntrustedExternal,
    )?
    .with_web_source(reference)?;
    Ok(BuiltinToolExecution {
        outcome: fetched.outcome,
        result,
    })
}

fn retain_document(
    document: &crate::web_fetch::FetchedDocument,
    store: Option<&ToolOutputStore>,
    attempt_id: Option<&ModelAttemptId>,
    effect_id: &EffectId,
) -> Result<(String, WebSourceReference), String> {
    let attempt_id = attempt_id.ok_or("web source retention requires a runtime attempt ID")?;
    let store = store.ok_or("retained web sources are unavailable in this runtime")?;
    let source = WebSourceMetadata {
        url: document.url.clone(),
        http_status: document.status,
        mime: document.mime.clone(),
        retrieved_at_unix_ms: document.retrieved_at_unix_ms,
        representation: if document.is_html {
            WebSourceRepresentation::HtmlText
        } else {
            WebSourceRepresentation::Utf8Text
        },
    };
    let reference = store
        .publish_web_source(&document.text, source)
        .map_err(|error| error.to_string())?;
    let header = format!(
        "source_available: true\nsource_attempt_id: {}\nsource_effect_id: {}\nrepresentation: {}\ncontent_version: sha256:{}\nsize_bytes: {}\nsource_read: web.read using attempt_id=source_attempt_id, effect_id=source_effect_id and byte_offset from a match or 0. Continue with next_byte until eof.\n",
        serde_json::to_string(attempt_id).expect("attempt IDs serialize as JSON strings"),
        serde_json::to_string(effect_id).expect("effect IDs serialize as JSON strings"),
        if document.is_html {
            "html_text"
        } else {
            "utf8_text"
        },
        reference.digest,
        reference.size_bytes,
    );
    Ok((header, reference))
}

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
    MAX_WEB_SOURCE_READ_BYTES
}

pub(super) fn normalize(input: &str) -> Result<(String, Vec<String>, Arguments), BuiltinToolError> {
    let wire: ArgumentsWire = parse_arguments(input)?;
    let attempt_id = ModelAttemptId::new(wire.attempt_id.clone())
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    let effect_id = EffectId::new(wire.effect_id.clone())
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    if !(MIN_WEB_SOURCE_READ_BYTES..=MAX_WEB_SOURCE_READ_BYTES).contains(&wire.byte_count) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{WEB_READ_OPERATION} byte_count must be between {MIN_WEB_SOURCE_READ_BYTES} and {MAX_WEB_SOURCE_READ_BYTES}"
        )));
    }
    let resource = format!(
        "web_source:{}",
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
        return read_failure("retained web sources are unavailable in this runtime");
    };
    let page = match store.read_web_source(
        &arguments.attempt_id,
        &arguments.effect_id,
        arguments.byte_offset,
        arguments.byte_count,
    ) {
        Ok(page) => page,
        Err(error) => return read_failure(&error.to_string()),
    };
    let Some(content) = render_page(arguments, &page) else {
        return read_failure("web source metadata leaves no room for a page in the tool result");
    };
    let result = ToolResult::text(
        content,
        ToolResultSensitivity::Public,
        ToolResultInjectionBoundary::UntrustedExternal,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Applied,
        result,
    })
}

fn render_page(arguments: &Arguments, page: &WebSourcePage) -> Option<String> {
    let mut end = page.text.len();
    loop {
        let next_offset = page.offset + end as u64;
        let eof = next_offset == page.reference.size_bytes;
        let header = serde_json::json!({
            "operation": WEB_READ_OPERATION,
            "source_url": page.reference.source.url,
            "http_status": page.reference.source.http_status,
            "mime": page.reference.source.mime,
            "retrieved_at_unix_ms": page.reference.source.retrieved_at_unix_ms,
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

fn read_failure(detail: &str) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let content = serde_json::json!({
        "operation": WEB_READ_OPERATION,
        "error": "source_unavailable",
        "detail": bounded_detail(detail),
    })
    .to_string();
    let result = ToolResult::text(
        content,
        ToolResultSensitivity::Public,
        ToolResultInjectionBoundary::UntrustedExternal,
    )?;
    Ok(BuiltinToolExecution {
        outcome: EffectOutcome::Failed,
        result,
    })
}

fn bounded_detail(detail: &str) -> String {
    let mut end = detail.len().min(4096);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    if end < detail.len() {
        format!("{}…", &detail[..end])
    } else {
        detail.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_fetch::{FetchCompletion, FetchContent, FetchedDocument};
    use codepursuit_core::{CasBlobReferenceV1, CasSensitivity, Sha256Digest};
    use codepursuit_protocol::SessionId;
    use codepursuit_storage::SqliteRuntimeJournal;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn source_store(directory: &TempDir) -> (SqliteRuntimeJournal, ToolOutputStore) {
        let mut journal = SqliteRuntimeJournal::create(
            directory.path().join("sources.db"),
            SessionId::new("web-source-test").unwrap(),
        )
        .unwrap();
        let cas_root = directory.path().join("cas");
        journal.bind_cas_root(&cas_root).unwrap();
        let store = journal.tool_output_store(&cas_root).unwrap();
        (journal, store)
    }

    fn document(text: String) -> FetchedDocument {
        FetchedDocument {
            url: "https://example.com/docs".to_owned(),
            status: 200,
            mime: "text/html".to_owned(),
            retrieved_at_unix_ms: 42,
            is_html: true,
            text,
        }
    }

    fn completed(document: FetchedDocument) -> FetchCompletion {
        FetchCompletion {
            outcome: EffectOutcome::Applied,
            content: FetchContent::Document(document),
        }
    }

    #[test]
    fn complete_fetch_saves_full_text_even_when_selected_preview_has_no_match() {
        let directory = TempDir::new().unwrap();
        let (journal, store) = source_store(&directory);
        let text = format!("{}\n完整来源🙂", "x".repeat(132_013));
        let attempt = ModelAttemptId::new("attempt\n\"one").unwrap();
        let effect = EffectId::new("effect\n\"two").unwrap();
        let selected = ["not-present".to_owned()];
        let execution = finish_fetch(
            completed(document(text.clone())),
            Some(&store),
            Some(&attempt),
            &effect,
            Some(&selected),
        )
        .unwrap();
        assert_eq!(execution.outcome, EffectOutcome::Applied);
        assert_eq!(
            execution.result.sensitivity(),
            ToolResultSensitivity::Public
        );
        assert_eq!(
            execution.result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        let reference = execution.result.web_source().unwrap();
        assert_eq!(reference.size_bytes, text.len() as u64);
        assert_eq!(
            reference.digest,
            format!("{:x}", Sha256::digest(text.as_bytes()))
        );
        assert_eq!(
            reference.source.representation,
            WebSourceRepresentation::HtmlText
        );
        let blob = CasBlobReferenceV1::new(
            Sha256Digest::from_lower_hex(&reference.digest).unwrap(),
            reference.size_bytes,
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap();
        assert_eq!(
            journal
                .read_cas_blob(directory.path().join("cas"), &blob)
                .unwrap(),
            text.as_bytes()
        );
        let (header, body) = execution
            .result
            .content()
            .as_str()
            .split_once(PAGE_SEPARATOR)
            .unwrap();
        let field = |name: &str| {
            header
                .lines()
                .find_map(|line| {
                    line.strip_prefix(name)
                        .and_then(|value| value.strip_prefix(": "))
                })
                .unwrap()
        };
        assert_eq!(field("source_available"), "true");
        assert_eq!(
            serde_json::from_str::<String>(field("source_attempt_id")).unwrap(),
            attempt.as_str()
        );
        assert_eq!(
            serde_json::from_str::<String>(field("source_effect_id")).unwrap(),
            effect.as_str()
        );
        assert_eq!(
            field("content_version"),
            format!("sha256:{}", reference.digest)
        );
        assert_eq!(field("size_bytes"), text.len().to_string());
        assert!(field("source_read").contains("web.read"));
        assert!(body.contains("no-match"));
        assert!(execution.result.len() <= MAX_TOOL_RESULT_BYTES);
    }

    #[test]
    fn publication_failure_keeps_http_observation_and_selected_preview_without_a_reference() {
        let directory = TempDir::new().unwrap();
        let (_journal, store) = source_store(&directory);
        std::fs::remove_dir_all(directory.path().join("cas")).unwrap();
        let attempt = ModelAttemptId::new("attempt").unwrap();
        let effect = EffectId::new("effect").unwrap();
        let selected = ["page-marker".to_owned()];
        let execution = finish_fetch(
            completed(document("page-marker: HTTP response succeeded".to_owned())),
            Some(&store),
            Some(&attempt),
            &effect,
            Some(&selected),
        )
        .unwrap();
        assert_eq!(execution.outcome, EffectOutcome::Applied);
        assert!(execution.result.web_source().is_none());
        assert_eq!(
            execution.result.sensitivity(),
            ToolResultSensitivity::Public
        );
        assert_eq!(
            execution.result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        let content = execution.result.content().as_str();
        assert!(content.contains("source_url: https://example.com/docs\nhttp_status: 200\nmime: text/html\nretrieved_at_unix_ms: 42\n"));
        assert!(content.contains("source_available: false\nsource_error: "));
        assert!(content.contains("page-marker: HTTP response succeeded"));
        assert!(!content.contains("omitted text is available with web.read"));
        assert!(!content.contains("source_attempt_id:"));
    }

    #[test]
    fn non_document_fetch_outcomes_are_preserved_without_publishing_sources() {
        let effect = EffectId::new("effect").unwrap();
        for (outcome, message) in [
            (EffectOutcome::Applied, "HTTP 302 redirect was not followed"),
            (EffectOutcome::Failed, "HTTP 400 body was not read"),
            (
                EffectOutcome::Cancelled,
                "cancelled before request dispatch",
            ),
            (
                EffectOutcome::OutcomeUnknown,
                "response lost after request dispatch",
            ),
        ] {
            let execution = finish_fetch(
                FetchCompletion {
                    outcome,
                    content: FetchContent::Message(message.to_owned()),
                },
                None,
                None,
                &effect,
                None,
            )
            .unwrap();
            assert_eq!(execution.outcome, outcome);
            assert_eq!(execution.result.content().as_str(), message);
            assert!(execution.result.web_source().is_none());
            assert_eq!(
                execution.result.injection_boundary(),
                ToolResultInjectionBoundary::UntrustedExternal
            );
        }
    }

    #[test]
    fn fetch_preview_counts_escaped_source_ids_and_keeps_the_complete_utf8_reference() {
        let directory = TempDir::new().unwrap();
        let (_journal, store) = source_store(&directory);
        let text = "界🙂".repeat(20_000);
        let mut document = document(text.clone());
        document.url = format!("https://example.com/{}", "x".repeat(8_000));
        document.mime = "text/plain".to_owned();
        document.is_html = false;
        let attempt = ModelAttemptId::new(format!("attempt{}", "\u{1}".repeat(8_000))).unwrap();
        let effect = EffectId::new("effect").unwrap();
        let execution = finish_fetch(
            completed(document),
            Some(&store),
            Some(&attempt),
            &effect,
            None,
        )
        .unwrap();
        assert_eq!(execution.outcome, EffectOutcome::Applied);
        assert!(execution.result.len() <= MAX_TOOL_RESULT_BYTES);
        let reference = execution.result.web_source().unwrap();
        assert_eq!(reference.size_bytes, text.len() as u64);
        assert_eq!(
            reference.source.representation,
            WebSourceRepresentation::Utf8Text
        );
        let (header, body) = execution
            .result
            .content()
            .as_str()
            .split_once(PAGE_SEPARATOR)
            .unwrap();
        assert!(header.contains("text_truncated: true"));
        let encoded_attempt = header
            .lines()
            .find_map(|line| line.strip_prefix("source_attempt_id: "))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<String>(encoded_attempt).unwrap(),
            attempt.as_str()
        );
        let preview = body
            .strip_suffix("\n[page text truncated to fit the tool result limit]")
            .unwrap();
        assert!(!preview.is_empty());
        assert!(text.starts_with(preview));
        assert!(preview.len() < text.len());
    }

    #[test]
    fn fetch_preview_reports_metadata_overflow_instead_of_truncating_source_identity() {
        let directory = TempDir::new().unwrap();
        let (_journal, store) = source_store(&directory);
        let attempt = ModelAttemptId::new("a".repeat(MAX_TOOL_RESULT_BYTES)).unwrap();
        let error = finish_fetch(
            completed(document("saved source".to_owned())),
            Some(&store),
            Some(&attempt),
            &EffectId::new("effect").unwrap(),
            None,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            BuiltinToolError::Result(codepursuit_protocol::InvalidToolResult::TooLarge { .. })
        ));
    }

    fn arguments(attempt: String, effect: &str) -> Arguments {
        Arguments {
            attempt_id: ModelAttemptId::new(attempt).unwrap(),
            effect_id: EffectId::new(effect).unwrap(),
            byte_offset: 0,
            byte_count: MAX_WEB_SOURCE_READ_BYTES,
        }
    }

    fn page(text: String, offset: u64, size_bytes: u64) -> WebSourcePage {
        let end = offset + text.len() as u64;
        let next_offset = (end < size_bytes).then_some(end);
        WebSourcePage {
            reference: WebSourceReference {
                digest: "a".repeat(64),
                size_bytes,
                source: WebSourceMetadata {
                    url: "https://example.com/docs".to_owned(),
                    http_status: 200,
                    mime: "text/html".to_owned(),
                    retrieved_at_unix_ms: 42,
                    representation: WebSourceRepresentation::HtmlText,
                },
            },
            text,
            offset,
            next_offset,
        }
    }

    #[test]
    fn page_metadata_preserves_identity_and_actual_utf8_window_under_result_budget() {
        let attempt_id = format!("attempt\"{}", "\n".repeat(10_000));
        let arguments = arguments(attempt_id.clone(), "effect\n\"two");
        let source = page("💡".repeat(12_288), 7, 200_000);
        let rendered = render_page(&arguments, &source).unwrap();
        assert!(rendered.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = rendered.split_once(PAGE_SEPARATOR).unwrap();
        assert!(!header.contains('\n'));
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["operation"], WEB_READ_OPERATION);
        assert_eq!(header["source_attempt_id"], attempt_id);
        assert_eq!(header["source_effect_id"], "effect\n\"two");
        assert_eq!(header["source_url"], "https://example.com/docs");
        assert_eq!(header["http_status"], 200);
        assert_eq!(header["mime"], "text/html");
        assert_eq!(header["retrieved_at_unix_ms"], 42);
        assert_eq!(header["representation"], "html_text");
        assert_eq!(
            header["content_version"],
            format!("sha256:{}", "a".repeat(64))
        );
        assert_eq!(header["byte_offset"], 7);
        assert_eq!(header["returned_bytes"], body.len());
        assert_eq!(header["size_bytes"], 200_000);
        assert_eq!(header["next_byte"], 7 + body.len());
        assert_eq!(header["eof"], false);
        assert!(!body.is_empty());
        assert!(body.len() < source.text.len());
        assert!(source.text.starts_with(body));
    }

    #[test]
    fn final_and_empty_pages_report_eof_without_a_next_byte() {
        let arguments = arguments("attempt".to_owned(), "effect");
        for (text, offset, size) in [("终💡", 3, 10), ("", 10, 10)] {
            let rendered = render_page(&arguments, &page(text.to_owned(), offset, size)).unwrap();
            let (header, body) = rendered.split_once(PAGE_SEPARATOR).unwrap();
            let header: serde_json::Value = serde_json::from_str(header).unwrap();
            assert_eq!(body, text);
            assert_eq!(header["returned_bytes"], text.len());
            assert!(header["next_byte"].is_null());
            assert_eq!(header["eof"], true);
        }
    }

    #[test]
    fn unavailable_store_is_a_failed_external_result() {
        let result = execute_read(None, &arguments("attempt".to_owned(), "effect")).unwrap();
        assert_eq!(result.outcome, EffectOutcome::Failed);
        assert_eq!(result.result.sensitivity(), ToolResultSensitivity::Public);
        assert_eq!(
            result.result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        assert!(result.result.web_source().is_none());
    }
}
