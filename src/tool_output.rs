//! Small human-readable excerpts of committed tool results; never a second result store.

use crate::tools::{
    PROCESS_TASK_RESIZE_OPERATION, PROCESS_TASK_WRITE_OPERATION, WEB_FETCH_OPERATION,
    WEB_READ_OPERATION,
};
use crate::{
    PROCESS_OUTPUT_READ_OPERATION, PROCESS_RUN_OPERATION, ToolView, VERIFICATION_RUN_OPERATION,
    WORKSPACE_SEARCH_OPERATION,
};
use codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1;
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectOutcome, ToolOutputStream, ToolResult, ToolResultContent,
    ToolResultSensitivity,
};

pub(crate) fn display_arguments(tool: &ToolView) -> std::borrow::Cow<'_, str> {
    if tool.principal_kind != crate::ToolPrincipalKindView::Lsp {
        return std::borrow::Cow::Borrowed(&tool.arguments);
    }
    let mut arguments: serde_json::Value = serde_json::from_str(&tool.arguments)
        .expect("committed LSP arguments remain canonical JSON");
    let document = arguments["document"]
        .as_object_mut()
        .expect("LSP intent has a document");
    // Existing schema-27 history can contain the former inline document snapshot.
    let Some(text) = document.remove("text") else {
        return std::borrow::Cow::Borrowed(&tool.arguments);
    };
    document.insert(
        "snapshot_bytes".to_owned(),
        serde_json::json!(text.as_str().expect("LSP snapshot is text").len()),
    );
    std::borrow::Cow::Owned(
        serde_json::to_string(&arguments).expect("LSP display metadata is serializable"),
    )
}

pub(crate) fn is_process(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && matches!(
            tool.operation.as_str(),
            PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
        )
}

pub(crate) fn is_terminal_input(tool: &ToolView) -> bool {
    is_builtin_operation(tool, PROCESS_TASK_WRITE_OPERATION)
}

pub(crate) const BACKGROUND_VERIFICATION_LABEL: &str = "Start verification";
pub(crate) const GOAL_COMPLETION_NOTICE: &str =
    "Agent reported complete. Full Goal coverage is unknown.";

pub(crate) fn is_background_verification(tool: &ToolView) -> bool {
    tool.operation == VERIFICATION_RUN_OPERATION && is_process(tool) && requested_background(tool)
}

fn requested_background(tool: &ToolView) -> bool {
    let arguments: serde_json::Value = serde_json::from_str(&tool.arguments)
        .expect("committed builtin arguments remain valid JSON");
    arguments
        .get("background")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

pub(crate) struct BackgroundLaunch<'a> {
    pub(crate) task_id: Option<&'a str>,
    pub(crate) state: Option<&'a str>,
    exit_code: Option<i64>,
    preview_port: Option<u64>,
    pub(crate) error: Option<&'a str>,
    pub(crate) detail: Option<&'a str>,
    pub(crate) verification: bool,
}

pub(crate) fn background_launch<'a>(
    tool: &ToolView,
    value: &'a serde_json::Value,
) -> Option<BackgroundLaunch<'a>> {
    let task_id = value["task_id"].as_str();
    if !is_process(tool)
        || (task_id.is_none() && value.get("ready").is_none() && !requested_background(tool))
    {
        return None;
    }
    Some(BackgroundLaunch {
        task_id,
        state: value["state"].as_str(),
        exit_code: value["exit_code"].as_i64(),
        preview_port: value["preview_port"].as_u64(),
        error: value["error"].as_str(),
        detail: value["detail"].as_str(),
        verification: tool.operation == VERIFICATION_RUN_OPERATION,
    })
}

impl BackgroundLaunch<'_> {
    pub(crate) fn heading(&self) -> Option<String> {
        let state = self.state?;
        if let (Some(id), Some(code)) = (self.task_id, self.exit_code) {
            return Some(format!("background task {id} · exit {code}"));
        }
        if let (Some(id), Some(port)) = (self.task_id, self.preview_port) {
            return Some(format!(
                "background task {id} · {state} · isolated preview port {port}"
            ));
        }
        Some(match self.task_id {
            Some(id) if self.verification => format!("background task {id} · {state} at launch"),
            Some(id) => format!("background task {id} · {state}"),
            None => format!("background launch · {state}"),
        })
    }
}

pub(crate) fn is_output_read(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == PROCESS_OUTPUT_READ_OPERATION
}

fn is_coding_output_read(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == crate::coding_child::CODING_OUTPUT_READ_OPERATION
}

fn is_provider_output_read(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == crate::tools::PROVIDER_OUTPUT_READ_OPERATION
}

fn is_coding_check_read(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == crate::coding_child::CODING_CHECK_READ_OPERATION
}

/// Both builtin discovery searches share the activity preview.
pub(crate) fn is_workspace_search(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && matches!(
            tool.operation.as_str(),
            WORKSPACE_SEARCH_OPERATION | crate::tools::REFERENCE_SEARCH_OPERATION
        )
}

fn is_git_read_file(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == crate::GIT_READ_FILE_OPERATION
}

fn is_builtin_operation(tool: &ToolView, operation: &str) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == operation
}

pub(crate) const WEB_FETCH_ACTIVITY_LABEL: &str = "Fetch page";
pub(crate) const WEB_READ_ACTIVITY_LABEL: &str = "Read saved page";

pub(crate) fn is_web(tool: &ToolView) -> bool {
    is_builtin_operation(tool, WEB_FETCH_OPERATION)
        || is_builtin_operation(tool, WEB_READ_OPERATION)
}

fn web_page_preview(tool: &ToolView, outcome: EffectOutcome, text: &str) -> Option<Vec<String>> {
    if outcome != EffectOutcome::Applied || !is_web(tool) {
        return None;
    }
    let (header, body) = text.split_once("\n\n--- untrusted page text ---\n")?;
    if is_builtin_operation(tool, WEB_FETCH_OPERATION) {
        let field = |name: &str| {
            header
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        };
        let status = field("http_status")?.parse::<u16>().ok()?;
        if (300..400).contains(&status) {
            return Some(head_tail(body, 3));
        }
        if !(200..300).contains(&status) {
            return None;
        }
        let availability = match field("source_available")? {
            "true" => "saved for later reading",
            "false" => "saved page unavailable",
            _ => return None,
        };
        let mut lines = vec![format!("Fetched page · {availability}")];
        if field("selection_applied") == Some("true") {
            let matched = field("selection_matched_lines")?.parse::<usize>().ok()?;
            lines.push(if matched == 0 {
                "Selected preview · no matching lines".to_owned()
            } else {
                let noun = if matched == 1 { "line" } else { "lines" };
                format!("Selected preview · {matched} matching {noun}")
            });
        }
        if field("text_truncated") == Some("true") {
            lines.push("Initial preview truncated".to_owned());
        }
        if let Some(reason) = field("source_error") {
            let reason: String = serde_json::from_str(reason).ok()?;
            lines.extend(head_tail(&reason, 3));
        }
        return Some(lines);
    }

    let header: serde_json::Value = serde_json::from_str(header).ok()?;
    if header["operation"].as_str() != Some(WEB_READ_OPERATION) {
        return None;
    }
    let url = header["source_url"].as_str()?;
    let start = header["byte_offset"].as_u64()?;
    let returned = header["returned_bytes"].as_u64()?;
    let end = start.checked_add(returned)?;
    let size = header["size_bytes"].as_u64()?;
    let continuation = if header["eof"].as_bool()? {
        "EOF".to_owned()
    } else {
        format!(
            "more available · next byte {}",
            header["next_byte"].as_u64()?
        )
    };
    Some(vec![
        format!("Saved page · {}", shorten_line(url)),
        format!("Bytes {start}..{end} of {size} · {continuation}"),
    ])
}

pub(crate) const GIT_GLOB_ACTIVITY_LABEL: &str = "Glob at commit";

pub(crate) fn is_git_glob(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.operation == crate::GIT_GLOB_OPERATION
}

fn git_glob_preview(tool: &ToolView, outcome: EffectOutcome, json: &str) -> Option<Vec<String>> {
    if !is_git_glob(tool) || outcome != EffectOutcome::Applied {
        return None;
    }
    let value: serde_json::Value =
        serde_json::from_str(json).expect("committed git.glob result remains valid JSON");
    let count = value["paths"]
        .as_array()
        .expect("successful git.glob results contain paths")
        .len();
    let paths = if count == 1 { "path" } else { "paths" };
    let continuation = if value["eof"]
        .as_bool()
        .expect("successful git.glob results contain EOF")
    {
        "EOF".to_owned()
    } else {
        let next = value["next_offset"]
            .as_u64()
            .expect("non-final git.glob pages contain a next offset");
        format!("more available · next offset {next}")
    };
    Some(vec![format!(
        "Matched {count} {paths} on this page · {continuation}"
    )])
}

fn directory_list_preview(
    tool: &ToolView,
    outcome: EffectOutcome,
    json: &str,
) -> Option<Vec<String>> {
    if tool.principal_kind != crate::ToolPrincipalKindView::Builtin
        || tool.principal_id != BUILTIN_TOOL_PRINCIPAL_ID_V1
        || !matches!(
            tool.operation.as_str(),
            crate::WORKSPACE_LIST_OPERATION | crate::tools::REFERENCE_LIST_OPERATION
        )
        || outcome != EffectOutcome::Applied
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let count = value.get("entries")?.as_array()?.len();
    let more = value.get("truncated")?.as_bool()?;
    let entries = if count == 1 { "entry" } else { "entries" };
    let continuation = if more {
        "more entries available"
    } else {
        "no more entries"
    };
    Some(vec![format!("Listed {count} {entries} · {continuation}")])
}

fn read_continuation_preview(
    tool: &ToolView,
    outcome: EffectOutcome,
    text: &str,
) -> Option<Vec<String>> {
    if tool.principal_kind != crate::ToolPrincipalKindView::Builtin
        || tool.principal_id != BUILTIN_TOOL_PRINCIPAL_ID_V1
        || !(matches!(
            tool.operation.as_str(),
            crate::WORKSPACE_READ_OPERATION | crate::tools::REFERENCE_READ_OPERATION
        ) || is_git_read_file(tool))
        || outcome != EffectOutcome::Applied
    {
        return None;
    }
    let metadata = if is_git_read_file(tool) {
        // git.read_file emits each metadata field on one line, escaping control
        // characters in identifiers, and separates the body with a blank line.
        text.split_once("\n\n")?.0
    } else {
        let arguments: serde_json::Value = serde_json::from_str(&tool.arguments).ok()?;
        let root_key = if tool.operation == crate::WORKSPACE_READ_OPERATION {
            "workspace_id"
        } else {
            "reference"
        };
        let root = arguments[root_key].as_str()?;
        let path = arguments["path"].as_str()?;
        text.strip_prefix(&format!("{root_key}: {root}\npath: {path}\n"))?
    };
    let next = metadata
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix("next_byte: "))?
        .parse::<u64>()
        .ok()?;
    Some(vec![format!("Read continues · next byte {next}")])
}

fn git_diff_page_preview(
    tool: &ToolView,
    outcome: EffectOutcome,
    text: &str,
) -> Option<Vec<String>> {
    if !is_git_read_only(tool)
        || tool.operation != crate::GIT_DIFF_OPERATION
        || outcome != EffectOutcome::Applied
    {
        return None;
    }
    let arguments: serde_json::Value = serde_json::from_str(&tool.arguments).ok()?;
    let workspace_id = arguments["workspace_id"].as_str()?;
    let page = crate::git_diff::DiffPageHeader::parse(text, workspace_id)?;
    let end = page.offset.checked_add(page.returned)?;
    let continuation = if let Some(next) = page.field("next_byte") {
        let next = next.parse::<u64>().ok()?;
        format!("more available · next byte {next}")
    } else if page.field("eof") == Some("true") {
        "EOF".to_owned()
    } else {
        return None;
    };
    let source = if page.field("output_source") == Some("captured") {
        "Saved diff"
    } else {
        "Diff"
    };
    let mut lines = vec![format!(
        "{source} bytes {}..{end} of {} · {continuation}",
        page.offset, page.size
    )];
    if page.field("output_source") == Some("captured") {
        lines.push("Reading the original observation".to_owned());
    } else if page.field("snapshot_available") == Some("true") {
        lines.push("Complete output saved for this open session".to_owned());
    } else if page.field("snapshot_available") == Some("false") {
        lines.push("Output exceeds the snapshot limit; continue by querying Git".to_owned());
    }
    if page.utf8_replacements > 0 {
        lines.push(format!(
            "{} invalid UTF-8 sequence(s) replaced",
            page.utf8_replacements
        ));
    }
    Some(lines)
}

fn search_preview(tool: &ToolView, outcome: EffectOutcome, text: &str) -> Option<Vec<String>> {
    if !is_workspace_search(tool)
        || !matches!(outcome, EffectOutcome::Applied | EffectOutcome::Cancelled)
    {
        return None;
    }
    // Workspace IDs and reference paths can contain newlines, including empty lines.
    // Skip the known details before looking for the end of the structured header.
    let arguments: serde_json::Value = serde_json::from_str(&tool.arguments).ok()?;
    let details = if tool.operation == WORKSPACE_SEARCH_OPERATION {
        format!("workspace_id: {}\n", arguments["workspace_id"].as_str()?)
    } else {
        let reference = arguments["reference"].as_str()?;
        let path = arguments["path"].as_str().unwrap_or(".");
        format!("reference: {reference}\npath: {path}\n")
    };
    let header = text
        .strip_prefix(&details)?
        .lines()
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let field = |name: &str| {
        header
            .iter()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    };
    let scan_complete = field("scan_complete")? == "true";
    let output_truncated = field("output_truncated") == Some("true");
    let paged = field("search_version").is_some();
    let omissions_page = paged && field("results_kind") == Some("omitted_lines");
    let first_match = field("first_long_match");
    if outcome != EffectOutcome::Cancelled
        && scan_complete
        && !output_truncated
        && !paged
        && first_match.is_none()
    {
        return None;
    }

    let mut lines = Vec::new();
    if outcome == EffectOutcome::Cancelled {
        lines.push("Search cancelled · results may be partial".to_owned());
    } else if !scan_complete {
        lines.push("Search incomplete · some eligible content was not scanned".to_owned());
    }
    if let Some(hit) =
        first_match.and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        && let Some(path) = hit["path"].as_str()
        && let Some(line) = hit["line"].as_u64()
        && let Some(offset) = hit["match_byte"].as_u64()
    {
        let root = if tool.operation == WORKSPACE_SEARCH_OPERATION {
            format!("workspace {:?}", arguments["workspace_id"].as_str()?)
        } else {
            format!("reference {:?}", arguments["reference"].as_str()?)
        };
        lines.push(format!("Match in {root} · {path:?}:{line} · byte {offset}"));
    }
    let skipped = field("overlong_lines_skipped").and_then(|count| count.parse::<usize>().ok());
    let affected =
        field("overlong_line_files_affected").and_then(|count| count.parse::<usize>().ok());
    if let (Some(skipped), Some(affected)) = (skipped.filter(|count| *count > 0), affected) {
        let line_limit = field("maximum_line_bytes")?;
        let mut summary =
            format!("Skipped {skipped} line(s) over {line_limit} bytes in {affected} file(s)");
        if outcome == EffectOutcome::Applied {
            summary.push_str("; scanning continued after skipped lines");
        }
        lines.push(summary);
        if !omissions_page {
            let mut locations = header
                .iter()
                .filter(|line| line.starts_with("omitted_line: "));
            lines.extend(locations.by_ref().take(2).map(|line| (*line).to_owned()));
            let unlisted = field("omitted_lines_unlisted")?.parse::<usize>().ok()?;
            let not_shown = unlisted + locations.count();
            if not_shown > 0 {
                lines.push(format!("Omitted line locations not shown: {not_shown}"));
            }
        }
    }
    if paged {
        let start = field("byte_offset")?.parse::<u64>().ok()?;
        let returned = field("returned_bytes")?.parse::<u64>().ok()?;
        let end = start.checked_add(returned)?;
        let size = field("size_bytes")?;
        let continuation = match field("eof")? {
            "true" => "EOF".to_owned(),
            "false" => format!("next byte {}", field("next_byte")?),
            _ => return None,
        };
        let source = if omissions_page {
            "Omitted lines ·"
        } else {
            "Search result"
        };
        lines.push(format!(
            "{source} bytes {start}..{end} of {size} · {continuation}"
        ));
    } else if output_truncated {
        lines.push(field("output_omitted_bytes").map_or_else(
            || "Search result output was truncated".to_owned(),
            |bytes| {
                format!(
                    "Search result output was truncated · {bytes} bytes omitted from model output"
                )
            },
        ));
    }
    Some(lines)
}

pub(crate) fn is_research(tool: &ToolView) -> bool {
    tool.operation == "agent.research"
}

pub(crate) fn is_hook(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Hook
}

fn reference_activity_operation(tool: &ToolView) -> Option<&'static str> {
    if tool.principal_kind != crate::ToolPrincipalKindView::Builtin
        || tool.principal_id != BUILTIN_TOOL_PRINCIPAL_ID_V1
    {
        return None;
    }
    match tool.operation.as_str() {
        crate::tools::REFERENCE_READ_OPERATION => Some(crate::WORKSPACE_READ_OPERATION),
        crate::tools::REFERENCE_LIST_OPERATION => Some(crate::WORKSPACE_LIST_OPERATION),
        crate::tools::REFERENCE_GLOB_OPERATION => Some(crate::WORKSPACE_GLOB_OPERATION),
        crate::tools::REFERENCE_SEARCH_OPERATION => Some(crate::WORKSPACE_SEARCH_OPERATION),
        _ => None,
    }
}

pub(crate) fn operation_label(tool: &ToolView) -> &'static str {
    if tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID
    {
        "Rewind"
    } else if is_output_read(tool) {
        "Read output"
    } else if is_coding_output_read(tool) {
        "Read coding output"
    } else if is_provider_output_read(tool) {
        "Read unfinished output"
    } else if is_coding_check_read(tool) {
        "Read coding check"
    } else if is_builtin_operation(tool, crate::history::HISTORY_LIST_OPERATION) {
        "History list"
    } else if is_builtin_operation(tool, crate::history::HISTORY_IMAGE_READ_OPERATION) {
        "Read history image"
    } else if is_builtin_operation(tool, crate::history::HISTORY_READ_OPERATION) {
        "Read history"
    } else if is_builtin_operation(tool, WEB_FETCH_OPERATION) {
        WEB_FETCH_ACTIVITY_LABEL
    } else if is_builtin_operation(tool, WEB_READ_OPERATION) {
        WEB_READ_ACTIVITY_LABEL
    } else if is_git_read_file(tool) {
        "Read at commit"
    } else if is_git_glob(tool) {
        GIT_GLOB_ACTIVITY_LABEL
    } else if is_background_verification(tool) {
        BACKGROUND_VERIFICATION_LABEL
    } else if tool.operation == crate::VERIFICATION_RUN_OPERATION {
        "Verify"
    } else if tool.operation == crate::PROCESS_RUN_OPERATION {
        "Run"
    } else if tool.operation == PROCESS_TASK_WRITE_OPERATION {
        "Terminal input"
    } else if tool.operation == PROCESS_TASK_RESIZE_OPERATION {
        "Resize terminal"
    } else if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
        if tool
            .resources
            .iter()
            .any(|resource| resource.starts_with("coding-source:"))
        {
            "Apply coding file"
        } else if tool
            .resources
            .iter()
            .any(|resource| resource.ends_with(":managed-move-source"))
        {
            "Move"
        } else if tool
            .resources
            .iter()
            .any(|resource| resource.ends_with(":managed-delete"))
        {
            "Delete"
        } else {
            "Edit"
        }
    } else if is_research(tool) {
        "Research"
    } else if tool.operation == crate::coding_child::CODING_OPERATION {
        let arguments: serde_json::Value = serde_json::from_str(&tool.arguments)
            .expect("canonical coding arguments remain valid JSON");
        if arguments["background"].as_bool() == Some(true) {
            "Start coding task"
        } else {
            "Coding child"
        }
    } else if tool.principal_kind == crate::ToolPrincipalKindView::Hook {
        "Check"
    } else {
        let operation = reference_activity_operation(tool).unwrap_or(tool.operation.as_str());
        match operation {
            codepursuit_core::GOAL_REPORT_OPERATION => "Goal report",
            crate::research::RESEARCH_STATUS_OPERATION => "Research status",
            crate::research::RESEARCH_WAIT_OPERATION => "Wait for research",
            crate::research::RESEARCH_STOP_OPERATION => "Stop research",
            crate::research::RESEARCH_RESULT_READ_OPERATION => "Read research answer",
            crate::coding_child::CODING_CHANGES_OPERATION => "Inspect coding changes",
            crate::coding_child::CODING_STATUS_OPERATION => "Coding status",
            crate::coding_child::CODING_STEER_OPERATION => "Guide coding task",
            crate::coding_child::CODING_WAIT_OPERATION => "Wait for coding task",
            crate::coding_child::CODING_STOP_OPERATION => "Stop coding task",
            crate::coding_child::CODING_RELEASE_OPERATION => "Release coding workspace",
            crate::WORKSPACE_READ_OPERATION => "Read",
            crate::WORKSPACE_LIST_OPERATION => "List",
            crate::WORKSPACE_GLOB_OPERATION => "Glob",
            crate::WORKSPACE_SEARCH_OPERATION => "Search",
            crate::GIT_STATUS_OPERATION => "Git status",
            crate::GIT_DIFF_OPERATION => "Diff",
            codepursuit_core::USER_ASK_OPERATION => "Question",
            codepursuit_core::TASK_PLAN_OPERATION => "Plan",
            "lsp.definition.v1" => "Definition",
            "lsp.references.v1" => "References",
            "lsp.hover.v1" => "Hover",
            "lsp.diagnostics.v1" => "Diagnostics",
            "lsp.wait_diagnostics.v1" => "Wait for diagnostics",
            "lsp.rename.v1" => "Preview rename",
            _ => "Tool",
        }
    }
}

fn activity_path(reference: Option<&str>, path: &str) -> String {
    match reference {
        Some(reference) => format!("{reference}:{path}"),
        None => path.to_owned(),
    }
}

fn read_subject(arguments: &serde_json::Value, reference: Option<&str>, path: &str) -> String {
    if arguments["image"] == true
        && let Some(root) = arguments["workspace_id"].as_str()
    {
        return format!("image · {root}:{path}");
    }
    activity_path(reference, path)
}

// A successful wait or query can report a failed child. Keep both outcomes visible.
fn child_observation(tool: &ToolView) -> Option<String> {
    let CanonicalToolOutcome::Effect(effect) = tool.outcome.as_ref()? else {
        return None;
    };
    let result = effect.result.as_ref()?;
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return None;
    }
    let ToolResultContent::Json(json) = result.content() else {
        return None;
    };
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut parts = Vec::new();
    if let Some(state) = value["state"].as_str() {
        let kind = if tool.principal_id == "research" {
            "Research"
        } else {
            "Coding"
        };
        parts.push(format!("{kind} task {state}"));
    }
    if let Some(delivery) = value["delivery"]
        .as_str()
        .or_else(|| value["guidance"]["delivery"].as_str())
    {
        parts.push(format!("Guidance {delivery}"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(crate) fn tool_subject(tool: &ToolView) -> String {
    if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
        if let Some((source, destination)) = managed_move_paths(tool) {
            return format!("{source} → {destination}");
        }
        if tool.principal_kind == crate::ToolPrincipalKindView::Builtin
            && tool.principal_id == codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID
        {
            return local_rewind_target(tool);
        }
        let (workspace_id, path, access) =
            crate::tools::parse_workspace_resource(&tool.resources[0])
                .expect("a managed mutation binds its Workspace target resource");
        assert!(matches!(access, "managed-write" | "managed-delete"));
        return format!("{workspace_id}:{path}");
    }
    let arguments: serde_json::Value =
        serde_json::from_str(&tool.arguments).expect("canonical Tool arguments remain valid JSON");
    if is_builtin_operation(tool, crate::history::HISTORY_LIST_OPERATION) {
        let kind = arguments["kind"].as_str().unwrap_or("all");
        return match arguments["before"].as_u64() {
            Some(before) => format!("{kind} · before {before}"),
            None => kind.to_owned(),
        };
    }
    if is_builtin_operation(tool, crate::history::HISTORY_IMAGE_READ_OPERATION) {
        let index = arguments["attachment_index"]
            .as_u64()
            .expect("canonical history image read selects an attachment");
        return format!("attachment {index}");
    }
    if is_builtin_operation(tool, crate::history::HISTORY_READ_OPERATION) {
        let offset = arguments["offset"].as_u64().unwrap_or(0);
        return format!("from byte {offset}");
    }
    if is_builtin_operation(tool, WEB_FETCH_OPERATION) {
        return arguments["url"]
            .as_str()
            .expect("web.fetch arguments contain a URL")
            .to_owned();
    }
    if is_builtin_operation(tool, WEB_READ_OPERATION) {
        return String::new();
    }
    if is_provider_output_read(tool) {
        let offset = arguments["byte_offset"]
            .as_u64()
            .expect("provider output read arguments contain a byte offset");
        return format!("from byte {offset}");
    }
    if is_coding_check_read(tool) {
        let index = arguments["check_index"]
            .as_u64()
            .expect("coding check read arguments contain an index");
        let offset = arguments["byte_offset"]
            .as_u64()
            .expect("coding check read arguments contain a byte offset");
        return format!("check {} · from byte {offset}", u128::from(index) + 1);
    }
    if is_output_read(tool) || is_coding_output_read(tool) {
        let stream = arguments["stream"]
            .as_str()
            .expect("output read arguments contain a stream");
        return format!(
            "{stream} from offset {}",
            arguments["offset"]
                .as_u64()
                .expect("output read arguments contain an offset")
        );
    }
    if tool.operation == crate::coding_child::CODING_CHANGES_OPERATION {
        return match arguments["path"].as_str() {
            Some(path) => format!(
                "{path} · from byte {}",
                arguments["byte_offset"]
                    .as_u64()
                    .expect("coding diff page has an offset")
            ),
            None => "changed files".to_owned(),
        };
    }
    if is_git_glob(tool) {
        let workspace_id = arguments["workspace_id"]
            .as_str()
            .expect("git.glob arguments contain a Workspace ID");
        let commit = arguments["commit"]
            .as_str()
            .expect("git.glob arguments contain a commit ID");
        let short = commit
            .get(..8)
            .expect("git.glob commits are full hexadecimal IDs");
        let pattern = arguments["pattern"]
            .as_str()
            .expect("git.glob arguments contain a pattern");
        let mut subject = format!("{workspace_id} @{short} · {pattern}");
        if let Some(offset) = arguments.get("offset").and_then(serde_json::Value::as_u64) {
            subject.push_str(&format!(" · offset {offset}"));
        }
        if let Some(limit) = arguments.get("limit").and_then(serde_json::Value::as_u64) {
            subject.push_str(&format!(" · limit {limit}"));
        }
        return subject;
    }
    if is_terminal_input(tool) {
        let task_id = arguments["task_id"]
            .as_str()
            .expect("process.task.write arguments contain a task ID");
        return crate::usage::display_identity(task_id);
    }
    if tool.operation == PROCESS_TASK_RESIZE_OPERATION {
        let rows = arguments["rows"]
            .as_u64()
            .expect("process.task.resize arguments contain rows");
        let cols = arguments["cols"]
            .as_u64()
            .expect("process.task.resize arguments contain columns");
        return format!("{cols}×{rows}");
    }
    if is_research(tool) {
        return arguments["task"]
            .as_str()
            .expect("subagent arguments contain a task")
            .to_owned();
    }
    if tool.operation == crate::coding_child::CODING_OPERATION {
        let task = arguments["task"]
            .as_str()
            .expect("coding child arguments contain a task");
        if arguments["background"].as_bool() == Some(true) {
            let single_line = task.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut chars = single_line.chars();
            let mut subject = chars.by_ref().take(80).collect::<String>();
            if chars.next().is_some() {
                subject.push('…');
            }
            return subject;
        }
        if arguments.get("child_session_id").is_some() {
            let child_session_id = arguments["child_session_id"]
                .as_str()
                .expect("coding child follow-up arguments contain a child Session ID");
            return format!("{child_session_id} · {task}");
        }
        return task.to_owned();
    }
    if tool.principal_kind == crate::ToolPrincipalKindView::RuntimeSubagent
        && matches!(
            tool.operation.as_str(),
            crate::research::RESEARCH_STATUS_OPERATION
                | crate::research::RESEARCH_WAIT_OPERATION
                | crate::research::RESEARCH_STOP_OPERATION
                | crate::coding_child::CODING_STATUS_OPERATION
                | crate::coding_child::CODING_STEER_OPERATION
                | crate::coding_child::CODING_WAIT_OPERATION
                | crate::coding_child::CODING_STOP_OPERATION
        )
    {
        let id = arguments["task_id"]
            .as_str()
            .expect("task control arguments contain a task ID");
        return match child_observation(tool) {
            Some(status) => format!("{status} · {id}"),
            None => id.to_owned(),
        };
    }
    if tool.operation == crate::coding_child::CODING_RELEASE_OPERATION {
        return arguments["child_session_id"]
            .as_str()
            .expect("coding release arguments contain a child Session ID")
            .to_owned();
    }
    if tool.operation == codepursuit_core::GOAL_REPORT_OPERATION {
        return arguments["status"]
            .as_str()
            .expect("Goal report arguments contain a status")
            .to_owned();
    }
    if tool.principal_kind == crate::ToolPrincipalKindView::Lsp {
        return arguments["document"]["path"]
            .as_str()
            .expect("LSP intent has a document path")
            .to_owned();
    }
    if tool.principal_kind == crate::ToolPrincipalKindView::Hook {
        return format!(
            "{} · {}",
            tool.principal_id,
            arguments["command"]
                .as_array()
                .expect("Hook intent binds a command")
                .iter()
                .map(|argument| {
                    argument
                        .as_str()
                        .expect("Hook command arguments are strings")
                })
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    let reference_operation = reference_activity_operation(tool);
    let operation = reference_operation.unwrap_or(tool.operation.as_str());
    let reference = reference_operation.map(|_| {
        arguments["reference"]
            .as_str()
            .expect("reference arguments contain a reference ID")
    });
    match operation {
        codepursuit_core::TASK_PLAN_OPERATION => {
            let steps = arguments["steps"]
                .as_array()
                .expect("task.plan arguments contain steps");
            let completed = steps
                .iter()
                .filter(|step| step["status"] == "completed")
                .count();
            return format!("{completed}/{} steps", steps.len());
        }
        crate::WORKSPACE_READ_OPERATION => {
            let path = arguments["path"]
                .as_str()
                .expect("read arguments contain a path");
            return read_subject(&arguments, reference, path);
        }
        crate::WORKSPACE_LIST_OPERATION => {
            let path = arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty() && *path != ".")
                .unwrap_or(".");
            return activity_path(reference, path);
        }
        crate::WORKSPACE_GLOB_OPERATION | crate::WORKSPACE_SEARCH_OPERATION => {
            let pattern = arguments["pattern"]
                .as_str()
                .expect("discovery arguments contain a pattern");
            let path = arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty() && *path != ".");
            let reference_path =
                reference.map(|reference| activity_path(Some(reference), path.unwrap_or(".")));
            let path = reference_path.as_deref().or(path);
            let include = if operation == crate::WORKSPACE_SEARCH_OPERATION {
                arguments
                    .get("include")
                    .and_then(serde_json::Value::as_str)
                    .filter(|include| !include.is_empty())
            } else {
                None
            };
            let mut subject = pattern.to_owned();
            if let Some(path) = path {
                subject.push_str(" in ");
                subject.push_str(path);
            }
            if let Some(include) = include {
                subject.push_str(" (include ");
                subject.push_str(include);
                subject.push(')');
            }
            return subject;
        }
        crate::GIT_STATUS_OPERATION
            if tool.principal_kind == crate::ToolPrincipalKindView::Builtin
                && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1 =>
        {
            return "workspace".to_owned();
        }
        crate::GIT_READ_FILE_OPERATION if is_git_read_file(tool) => {
            let workspace_id = arguments["workspace_id"]
                .as_str()
                .expect("git.read_file arguments contain a Workspace ID");
            let path = arguments["path"]
                .as_str()
                .expect("git.read_file arguments contain a path");
            let commit = arguments["commit"]
                .as_str()
                .expect("git.read_file arguments contain a commit ID");
            let short = commit
                .get(..8)
                .expect("git.read_file commits are full hexadecimal IDs");
            return format!("{workspace_id}:{path} @{short}");
        }
        crate::GIT_DIFF_OPERATION
            if tool.principal_kind == crate::ToolPrincipalKindView::Builtin
                && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1 =>
        {
            let base = arguments.get("base").and_then(serde_json::Value::as_str);
            let head = arguments.get("head").and_then(serde_json::Value::as_str);
            let scope = match (base, head) {
                (Some(base), Some(head)) => {
                    let comparison = if arguments["merge_base"].as_bool().unwrap_or(false) {
                        "merge-base"
                    } else {
                        "exact"
                    };
                    format!("{comparison} · {base} → {head}")
                }
                (Some(base), None) => format!("baseline · {base}"),
                (None, Some(head)) => format!("empty tree → {head}"),
                (None, None) => {
                    if arguments["staged"]
                        .as_bool()
                        .expect("git.diff arguments contain a staged flag")
                    {
                        "staged".to_owned()
                    } else {
                        "unstaged".to_owned()
                    }
                }
            };
            let path = arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty() && *path != ".");
            return match path {
                Some(path) => format!("{scope} · {path}"),
                None => scope,
            };
        }
        _ => {}
    }
    if let Some(command) = approval_command(&arguments["argv"]) {
        return command;
    }
    for key in ["path", "pattern", "include", "query", "cwd"] {
        if let Some(value) = arguments.get(key).and_then(serde_json::Value::as_str)
            && !value.is_empty()
        {
            return value.to_owned();
        }
    }
    tool.resources.first().cloned().unwrap_or_default()
}

pub(crate) fn approval_action_summary(tool: &ToolView) -> String {
    if is_terminal_input(tool) {
        let label = crate::input::ui_text("task", "任务");
        return format!("{label} \"{}\"", tool_subject(tool));
    }
    if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
        return managed_workspace_action_summary(&tool.resources)
            .unwrap_or_else(|| "managed workspace edit".to_owned());
    }
    let arguments: serde_json::Value =
        serde_json::from_str(&tool.arguments).expect("canonical Tool arguments remain valid JSON");
    let mut summary = match tool.operation.as_str() {
        crate::WORKSPACE_READ_OPERATION | crate::WORKSPACE_LIST_OPERATION => arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
            .map(|path| read_subject(&arguments, None, path)),
        crate::WORKSPACE_GLOB_OPERATION | crate::WORKSPACE_SEARCH_OPERATION => {
            let pattern = arguments
                .get("pattern")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let path = arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty() && *path != ".");
            let include = arguments
                .get("include")
                .and_then(serde_json::Value::as_str)
                .filter(|include| !include.is_empty());
            let mut text = pattern.to_owned();
            if let Some(path) = path {
                text.push_str(" in ");
                text.push_str(path);
            }
            if let Some(include) = include {
                text.push_str(" (include ");
                text.push_str(include);
                text.push(')');
            }
            (!text.is_empty()).then_some(text)
        }
        crate::PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION => {
            approval_command(&arguments["argv"])
        }
        _ => approval_command(&arguments["command"]).or_else(|| {
            arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
        }),
    };
    if summary.is_none() {
        summary = tool.resources.first().cloned();
    }
    let summary = summary.unwrap_or_else(|| "declared intent".to_owned());
    if summary.chars().nth(240).is_none() {
        return summary;
    }
    let tail = summary.char_indices().rev().nth(79).unwrap().0;
    let head = summary.char_indices().nth(157).unwrap().0;
    format!("{} … {}", &summary[..head], &summary[tail..])
}

fn approval_command(argv: &serde_json::Value) -> Option<String> {
    let args = argv.as_array()?;
    if args.is_empty() {
        return None;
    }
    Some(
        args.iter()
            .map(|arg| match arg.as_str() {
                Some(text)
                    if !text.is_empty()
                        && text
                            .chars()
                            .all(|c| c.is_alphanumeric() || "_./:@%+=,-".contains(c)) =>
                {
                    text.to_owned()
                }
                _ => arg.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn managed_workspace_action_summary(resources: &[String]) -> Option<String> {
    let parsed_resources = resources
        .iter()
        .filter_map(|resource| crate::tools::parse_workspace_resource(resource))
        .collect::<Vec<_>>();
    let source = parsed_resources
        .iter()
        .find(|(_, _, access)| *access == "managed-move-source");
    let destination = parsed_resources
        .iter()
        .find(|(_, _, access)| *access == "managed-move-destination");
    if let (
        Some((source_workspace_id, source_path, _)),
        Some((destination_workspace_id, destination_path, _)),
    ) = (source, destination)
    {
        return Some(format!(
            "{source_workspace_id}:{source_path} → {destination_workspace_id}:{destination_path}"
        ));
    }
    parsed_resources
        .into_iter()
        .find(|(_, _, access)| matches!(*access, "managed-write" | "managed-delete"))
        .map(|(workspace_id, path, _)| format!("{workspace_id}:{path}"))
}

pub(crate) fn managed_move_paths(tool: &ToolView) -> Option<(String, String)> {
    if tool.operation != codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
        return None;
    }
    let (source_id, source_path, source_access) = tool.resources.iter().find_map(|resource| {
        let (workspace_id, path, access) = crate::tools::parse_workspace_resource(resource)?;
        (access == "managed-move-source").then_some((workspace_id, path, access))
    })?;
    let (destination_id, destination_path, destination_access) =
        tool.resources.iter().find_map(|resource| {
            let (workspace_id, path, access) = crate::tools::parse_workspace_resource(resource)?;
            (access == "managed-move-destination").then_some((workspace_id, path, access))
        })?;
    assert_eq!(
        source_id, destination_id,
        "managed move stays within one Workspace"
    );
    assert_eq!(source_access, "managed-move-source");
    assert_eq!(destination_access, "managed-move-destination");
    Some((
        format!("{source_id}:{source_path}"),
        format!("{destination_id}:{destination_path}"),
    ))
}

fn local_rewind_target(tool: &ToolView) -> String {
    const PREFIX: &str = "skein-managed-mutation-intent-v1";
    let mut arguments = tool
        .arguments
        .strip_prefix(PREFIX)
        .expect("a local rewind uses canonical managed mutation arguments");
    let _mutation_id = next_canonical_field(&mut arguments);
    let workspace_id = next_canonical_field(&mut arguments);
    let path = next_canonical_field(&mut arguments);
    format!("{workspace_id}:{path}")
}

fn next_canonical_field<'a>(arguments: &mut &'a str) -> &'a str {
    assert!(
        arguments.starts_with('|'),
        "canonical managed mutation arguments use length-prefixed fields"
    );
    *arguments = &arguments[1..];
    let (length, value) = arguments
        .split_once(':')
        .expect("canonical managed mutation field has a length");
    let length = length
        .parse::<usize>()
        .expect("canonical managed mutation field length is numeric");
    assert!(
        value.len() >= length,
        "canonical managed mutation field is not truncated"
    );
    let (field, remainder) = value.split_at(length);
    *arguments = remainder;
    field
}

pub(crate) struct VerificationSummary {
    pub(crate) conclusion: String,
    pub(crate) exit_code: Option<i64>,
    pub(crate) elapsed_ms: Option<u64>,
}

pub(crate) fn verification_summary(tool: &ToolView) -> Option<VerificationSummary> {
    if !is_hook(tool) && (!is_process(tool) || tool.operation != VERIFICATION_RUN_OPERATION) {
        return None;
    }
    let CanonicalToolOutcome::Effect(effect) = tool.outcome.as_ref()? else {
        return None;
    };
    let result = effect.result.as_ref()?;
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return None;
    }
    let ToolResultContent::Json(result) = result.content() else {
        return None;
    };
    let value: serde_json::Value =
        serde_json::from_str(result).expect("canonical verification result remains valid JSON");
    if is_hook(tool) {
        return Some(VerificationSummary {
            conclusion: match value["exit_code"].as_i64() {
                Some(0) => "passed".to_owned(),
                Some(_) => "failed".to_owned(),
                None => format!(
                    "no conclusion ({})",
                    value["termination"]
                        .as_str()
                        .expect("Hook termination is text"),
                ),
            },
            exit_code: value["exit_code"].as_i64(),
            elapsed_ms: None,
        });
    }
    Some(VerificationSummary {
        // Foreground verification includes an explicit null when inconclusive.
        // Background launch results have no conclusion field.
        conclusion: match value.get("conclusion")? {
            serde_json::Value::Null => format!(
                "no conclusion ({})",
                value["termination"]
                    .as_str()
                    .expect("verification termination is text"),
            ),
            serde_json::Value::String(conclusion) => conclusion.clone(),
            _ => unreachable!("verification conclusion is text or null"),
        },
        exit_code: value["exit_code"].as_i64(),
        elapsed_ms: value["elapsed_ms"].as_u64(),
    })
}

/// Report known capture gaps separately from bytes omitted by the size limit.
pub(crate) fn capture_gap(value: &serde_json::Value, stream: &str) -> Option<String> {
    let end = value.get(format!("{stream}_capture_end"))?.as_str()?;
    (end != "eof").then(|| format!("{stream}: output incomplete (capture ended: {end})"))
}

fn git_capture_gaps(text: &str) -> Vec<String> {
    text.lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let (key, end) = line.split_once(": ")?;
            let stream = key.strip_suffix("_capture_end")?;
            (matches!(stream, "stdout" | "stderr") && end != "eof")
                .then(|| format!("{stream}: output incomplete (capture ended: {end})"))
        })
        .collect()
}

pub(crate) fn edit_needs_rule_review(tool: &ToolView) -> bool {
    tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1
        && matches!(&tool.outcome, Some(CanonicalToolOutcome::NotExecuted(result))
            if matches!(result.reason, codepursuit_protocol::ToolNotExecutedReason::ProposalRejected { .. }))
}

pub(crate) fn preview(tool: &ToolView) -> Vec<String> {
    if edit_needs_rule_review(tool) {
        return vec![
            "Edit skipped pending review of the current rules. See /status for sources.".to_owned(),
        ];
    }
    let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
        return Vec::new();
    };
    let Some(result) = &effect.result else {
        return Vec::new();
    };
    let process = is_process(tool);
    let hook = is_hook(tool);
    let research = is_research(tool);
    let output_read = is_output_read(tool);
    let failed = effect.outcome == EffectOutcome::Failed;
    let sensitive = result.sensitivity() == ToolResultSensitivity::Sensitive;
    if is_builtin_operation(tool, codepursuit_core::GOAL_REPORT_OPERATION)
        && effect.outcome == EffectOutcome::Applied
        && !sensitive
        && tool_subject(tool) == "complete"
    {
        // Only display the runtime's summary, never lines from the Agent's reason.
        if let ToolResultContent::Text(text) = result.content()
            && text.starts_with(GOAL_COMPLETION_NOTICE)
            && let Some((report, _)) = text.split_once("\n\n")
        {
            return report.lines().map(shorten_line).collect();
        }
        return vec![format!(
            "{GOAL_COMPLETION_NOTICE} See /goal status for checks."
        )];
    }
    let web_failure = is_web(tool) && effect.outcome != EffectOutcome::Applied;
    let web_preview = match (sensitive, result.content()) {
        (false, ToolResultContent::Text(text)) => web_page_preview(tool, effect.outcome, text),
        _ => None,
    };
    let search_preview = match (sensitive, result.content()) {
        (false, ToolResultContent::Text(text)) => search_preview(tool, effect.outcome, text),
        _ => None,
    };
    let read_preview = match (sensitive, result.content()) {
        (false, ToolResultContent::Json(json))
            if tool.principal_kind == crate::ToolPrincipalKindView::Builtin
                && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
                && tool.operation == crate::WORKSPACE_READ_OPERATION =>
        {
            let info: serde_json::Value =
                serde_json::from_str(json).expect("valid workspace read result");
            if let Some(detail) = info["detail"].as_str() {
                Some(head_tail(detail, 3))
            } else {
                result.image_references().first().map(|image| {
                    vec![format!(
                        "Attached {}×{} px · {} · {} bytes",
                        info["width"], info["height"], image.media_type, image.size_bytes
                    )]
                })
            }
        }
        (false, ToolResultContent::Text(text)) => {
            read_continuation_preview(tool, effect.outcome, text)
        }
        _ => None,
    };
    let diff_preview = match (sensitive, result.content()) {
        (false, ToolResultContent::Text(text)) => git_diff_page_preview(tool, effect.outcome, text),
        _ => None,
    };
    let list_preview = match (sensitive, result.content()) {
        (false, ToolResultContent::Json(json)) => {
            directory_list_preview(tool, effect.outcome, json)
        }
        _ => None,
    };
    let glob_preview = match (sensitive, result.content()) {
        (false, ToolResultContent::Json(json)) => git_glob_preview(tool, effect.outcome, json),
        _ => None,
    };
    let git_gaps = match (sensitive, is_git_read_only(tool), result.content()) {
        (false, true, ToolResultContent::Text(text)) => git_capture_gaps(text),
        _ => Vec::new(),
    };
    if !process
        && !research
        && !hook
        && !output_read
        && effect.outcome != EffectOutcome::Failed
        && !web_failure
        && web_preview.is_none()
        && search_preview.is_none()
        && read_preview.is_none()
        && diff_preview.is_none()
        && list_preview.is_none()
        && glob_preview.is_none()
        && git_gaps.is_empty()
    {
        return Vec::new();
    }
    if sensitive {
        return vec!["Sensitive output withheld".to_owned()];
    }
    if let Some(preview) = web_preview {
        return preview;
    }
    if web_failure {
        let text = result.content().as_str();
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
            && let Some(error) = value["error"].as_str()
        {
            let mut lines = vec![shorten_line(error)];
            if let Some(detail) = value["detail"].as_str() {
                lines.extend(head_tail(detail, 3));
            }
            return lines;
        }
        return head_tail(text, 3);
    }
    if let Some(preview) = search_preview {
        return preview;
    }
    if let Some(preview) = read_preview {
        return preview;
    }
    if let Some(mut preview) = diff_preview {
        preview.extend(git_gaps);
        return preview;
    }
    if let Some(preview) = list_preview {
        return preview;
    }
    if let Some(preview) = glob_preview {
        return preview;
    }
    match result.content() {
        ToolResultContent::Json(json) => {
            let value: serde_json::Value =
                serde_json::from_str(json).expect("committed Tool JSON remains valid");
            if research {
                if let Some(summary) = value.get("summary").and_then(serde_json::Value::as_str) {
                    return tail(summary, 3);
                }
                if value.get("state").and_then(serde_json::Value::as_str) == Some("accepted") {
                    let task_id = value
                        .get("task_id")
                        .and_then(serde_json::Value::as_str)
                        .expect("accepted background research has a task ID");
                    return vec![format!("Background task accepted · {task_id}")];
                }
                if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
                    return vec![error.to_owned()];
                }
                return value
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .map(|state| vec![format!("Research {state}")])
                    .unwrap_or_else(|| {
                        vec!["Research result available in task details".to_owned()]
                    });
            }
            if is_output_read(tool) {
                let mut lines = Vec::new();
                if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
                    lines.push(error.to_owned());
                    if let Some(detail) = value.get("detail").and_then(serde_json::Value::as_str) {
                        lines.push(detail.to_owned());
                    }
                    return lines;
                }
                if let Some(offset) = value.get("offset").and_then(serde_json::Value::as_u64) {
                    let next = value
                        .get("next_offset")
                        .and_then(serde_json::Value::as_u64)
                        .map_or_else(
                            || "end of retained output".to_owned(),
                            |next| next.to_string(),
                        );
                    lines.push(format!("offset {offset} · next {next}"));
                }
                if let Some(bytes) = value.get("bytes").and_then(serde_json::Value::as_str) {
                    lines.extend(tail(bytes, 8));
                }
                return lines;
            }
            if process || hook {
                let mut lines = Vec::new();
                if let Some(launch) = background_launch(tool, &value) {
                    let Some(heading) = launch.heading() else {
                        return head_tail(json, 3);
                    };
                    lines.push(heading);
                    if let Some(error) = launch.error {
                        lines.push(format!("error: {error}"));
                    }
                    if let Some(detail) = launch.detail {
                        lines.push(format!("detail: {}", shorten_line(detail)));
                    }
                    return lines;
                }
                let verification = tool.operation == VERIFICATION_RUN_OPERATION;
                let failed_verification = verification && value["conclusion"] != "passed";
                if tool.operation == PROCESS_RUN_OPERATION || hook {
                    let termination = value["termination"]
                        .as_str()
                        .expect("builtin process termination is text");
                    if let Some(exit) = value["exit_code"].as_i64() {
                        lines.push(format!("exit {exit}"));
                    } else {
                        lines.push(termination.to_owned());
                    }
                }
                lines.extend(
                    ["stdout", "stderr"]
                        .into_iter()
                        .filter_map(|stream| capture_gap(&value, stream)),
                );
                for stream in ["stdout", "stderr"] {
                    let stream_name = stream;
                    let omitted = value[format!("{stream}_omitted_bytes")]
                        .as_u64()
                        .expect("builtin process omission counts are unsigned integers");
                    if omitted > 0 {
                        let stream_kind = if stream == "stdout" {
                            ToolOutputStream::Stdout
                        } else {
                            ToolOutputStream::Stderr
                        };
                        let unavailable = value
                            .get(format!("{stream}_artifact_unavailable"))
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let availability = if output_reference(result, stream_kind).is_some() {
                            "not shown; retained output available"
                        } else if unavailable {
                            "unavailable; retained artifact could not be saved"
                        } else {
                            "not captured"
                        };
                        lines.push(format!("{stream_name}: … {omitted} bytes {availability}"));
                    }
                    let text = value[stream_name]
                        .as_str()
                        .expect("builtin process results have text output streams");
                    let excerpt = if failed_verification {
                        head_tail(text, 8)
                    } else if failed {
                        head_tail(text, 3)
                    } else {
                        tail(text, 3)
                    };
                    if !excerpt.is_empty() {
                        lines.extend(
                            excerpt
                                .into_iter()
                                .map(|line| format!("{stream_name}: {line}")),
                        );
                    }
                }
                lines
            } else if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
                head_tail(error, 3)
            } else {
                head_tail(json, 3)
            }
        }
        ToolResultContent::Text(text) if failed => {
            let mut lines = git_gaps;
            lines.extend(failed_text_preview(tool, text));
            lines
        }
        ToolResultContent::Text(_) if !git_gaps.is_empty() => git_gaps,
        ToolResultContent::Text(text) => tail(text, 3),
    }
}

/// Compact, truthful rendering for a user-owned shell Turn. The returned
/// strings remain untrusted process output until the CLI/TUI terminal escaping
/// layer displays them.
pub(crate) fn local_shell_preview(
    outcome: Option<EffectOutcome>,
    result: Option<&ToolResult>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(outcome) = outcome {
        lines.push(format!("outcome: {}", local_shell_outcome_label(outcome)));
    }
    let Some(result) = result else {
        if outcome.is_none() {
            lines.push("process is running".to_owned());
        } else {
            lines.push("result unavailable".to_owned());
        }
        return lines;
    };
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        lines.push("Sensitive output withheld".to_owned());
        return lines;
    }
    let ToolResultContent::Json(json) = result.content() else {
        lines.push("result format unavailable".to_owned());
        return lines;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        lines.push("result format unavailable".to_owned());
        return lines;
    };
    for field in ["sandbox", "filesystem", "network"] {
        if let Some(value) = value.get(field).and_then(serde_json::Value::as_str) {
            lines.push(format!("{field}: {value}"));
        }
    }
    let termination = value.get("termination").and_then(serde_json::Value::as_str);
    let exit_code = value.get("exit_code").and_then(serde_json::Value::as_i64);
    if let Some(exit_code) = exit_code {
        lines.push(format!(
            "termination: {} · exit {exit_code}",
            termination.unwrap_or("unknown")
        ));
    } else if let Some(termination) = termination {
        lines.push(format!("termination: {termination}"));
    }
    lines.extend(
        ["stdout", "stderr"]
            .into_iter()
            .filter_map(|stream| capture_gap(&value, stream)),
    );
    for stream in ["stdout", "stderr"] {
        let omitted = value
            .get(format!("{stream}_omitted_bytes"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if omitted > 0 {
            lines.push(format!(
                "{stream}: {omitted} bytes unavailable (no retained artifact)"
            ));
        }
        let text = value
            .get(stream)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let excerpts = if outcome == Some(EffectOutcome::Failed) {
            head_tail(text, 6)
        } else {
            tail(text, 6)
        };
        lines.extend(excerpts.into_iter().map(|line| format!("{stream}: {line}")));
    }
    lines
}

fn local_shell_outcome_label(outcome: EffectOutcome) -> &'static str {
    match outcome {
        EffectOutcome::Applied => "completed",
        EffectOutcome::Failed => "failed",
        EffectOutcome::TimedOut => "timed out",
        EffectOutcome::Cancelled => "cancelled",
        EffectOutcome::OutcomeUnknown => "outcome unknown",
    }
}

fn failed_text_preview(tool: &ToolView, text: &str) -> Vec<String> {
    if is_git_read_only(tool) || is_git_read_file(tool) {
        return failed_git_text_preview(text);
    }
    head_tail(text, 3)
}

fn is_git_read_only(tool: &ToolView) -> bool {
    tool.principal_kind == crate::ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && matches!(
            tool.operation.as_str(),
            crate::GIT_STATUS_OPERATION | crate::GIT_DIFF_OPERATION
        )
}

fn failed_git_text_preview(text: &str) -> Vec<String> {
    let Some((_, streams)) = text.split_once("\n\nstdout:\n") else {
        return head_tail(text, 3);
    };
    let Some((stdout, stderr)) = streams.split_once("\n\nstderr:\n") else {
        return head_tail(text, 3);
    };
    let (stream_name, stream) = if !stderr.trim().is_empty() {
        ("stderr", stderr)
    } else if !stdout.trim().is_empty() {
        ("stdout", stdout)
    } else {
        return head_tail(text, 3);
    };
    head_tail(stream, 3)
        .into_iter()
        .map(|line| format!("{stream_name}: {line}"))
        .collect()
}

fn output_reference(
    result: &ToolResult,
    stream: ToolOutputStream,
) -> Option<&codepursuit_protocol::ToolOutputReference> {
    result
        .output_references()
        .iter()
        .find(|reference| reference.stream == stream)
}

pub(crate) fn tail(text: &str, limit: usize) -> Vec<String> {
    let mut retained = text.lines().rev().take(limit).collect::<Vec<_>>();
    retained.reverse();
    let mut lines = retained.into_iter().map(shorten_line).collect::<Vec<_>>();
    if text.lines().nth(limit).is_some() {
        lines.insert(0, "… earlier captured output omitted".to_owned());
    }
    lines
}

fn head_tail(text: &str, limit: usize) -> Vec<String> {
    if text.lines().nth(limit).is_none() {
        return text.lines().map(shorten_line).collect();
    }

    // Keep the first diagnostic line while leaving most of the existing tail budget intact;
    // failure conclusions commonly appear as a short block at the end of the stream.
    let mut lines = vec![shorten_line(
        text.lines().next().expect("a long text has a first line"),
    )];
    lines.push("… middle captured output omitted".to_owned());
    let mut retained = text.lines().rev().take(limit - 1).collect::<Vec<_>>();
    retained.reverse();
    lines.extend(retained.into_iter().map(shorten_line));
    lines
}

fn shorten_line(line: &str) -> String {
    let mut characters = line.chars();
    let mut shortened: String = characters.by_ref().take(240).collect();
    if characters.next().is_some() {
        shortened.push_str(" …");
    }
    shortened
}

#[cfg(test)]
mod tests {
    use super::{display_arguments, operation_label, preview, tool_subject};
    use crate::{
        EffectRecoveryView, ToolEffectView, ToolPrincipalKindView, ToolView, ToolViewState,
    };
    use codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1;
    use codepursuit_protocol::{
        CanonicalToolOutcome, EffectId, EffectOutcome, ModelAttemptId, ToolCallId, ToolResult,
        ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
    };

    #[test]
    fn managed_mutation_summary_uses_decoded_workspace_ids_and_colon_paths() {
        assert_eq!(
            super::managed_workspace_action_summary(&[
                "workspace:team%3Arepo:src/file:name.rs:managed-write".to_owned(),
            ])
            .as_deref(),
            Some("team:repo:src/file:name.rs")
        );
        assert_eq!(
            super::managed_workspace_action_summary(&[
                "workspace:team%3Arepo:src/source:name.rs:managed-move-source".to_owned(),
                "workspace:team%3Arepo:src/target:name.rs:managed-move-destination".to_owned(),
            ])
            .as_deref(),
            Some("team:repo:src/source:name.rs → team:repo:src/target:name.rs")
        );
    }

    #[test]
    fn approval_keeps_argument_boundaries_and_the_end_of_a_long_command() {
        let mut tool = ToolView {
            turn_id: TurnId::new("approval-turn").unwrap(),
            attempt_id: ModelAttemptId::new("approval-attempt").unwrap(),
            tool_call_id: ToolCallId::new("approval-call").unwrap(),
            intent_digest: "sha256:approval".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::VERIFICATION_RUN_OPERATION.to_owned(),
            arguments: r#"{"argv":["python3","report.py","a b"]}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::ApprovalPending,
            outcome: None,
        };
        let single = super::approval_action_summary(&tool);
        tool.arguments = r#"{"argv":["python3","report.py","a","b"]}"#.to_owned();
        assert_ne!(single, super::approval_action_summary(&tool));
        for flag in ["--dry-run", "--apply"] {
            tool.arguments =
                serde_json::json!({"argv": ["python3", "report.py", "x".repeat(235), flag]})
                    .to_string();
            let summary = super::approval_action_summary(&tool);
            assert!(
                summary.starts_with("python3 report.py") && summary.ends_with(flag),
                "{summary}"
            );
            assert!(summary.contains('…'));
        }
    }

    #[test]
    fn history_activity_is_concise_and_keeps_source_identity_in_details() {
        let mut tool = ToolView {
            turn_id: TurnId::new("history-activity-turn").unwrap(),
            attempt_id: ModelAttemptId::new("history-activity-attempt").unwrap(),
            tool_call_id: ToolCallId::new("history-activity-call").unwrap(),
            intent_digest: "sha256:history-activity".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::history::HISTORY_LIST_OPERATION.to_owned(),
            arguments: r#"{"kind":"verification","before":42}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };
        assert_eq!(operation_label(&tool), "History list");
        assert_eq!(tool_subject(&tool), "verification · before 42");

        tool.operation = crate::history::HISTORY_READ_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "ledger_index": 7,
            "source_id": "sha256:identity",
            "offset": 4096,
        })
        .to_string();
        assert_eq!(operation_label(&tool), "Read history");
        assert_eq!(tool_subject(&tool), "from byte 4096");
        let details: serde_json::Value = serde_json::from_str(&display_arguments(&tool)).unwrap();
        assert_eq!(details["ledger_index"], 7);
        assert_eq!(details["source_id"], "sha256:identity");
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: EffectId::new("history-activity-effect").unwrap(),
                outcome: EffectOutcome::Applied,
                result: Some(
                    ToolResult::json(
                        r#"{"text":"original history text"}"#,
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            },
        ));
        assert!(preview(&tool).is_empty());

        tool.operation = crate::history::HISTORY_IMAGE_READ_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "ledger_index": 7,
            "source_id": "sha256:identity",
            "attachment_index": 2,
        })
        .to_string();
        assert_eq!(operation_label(&tool), "Read history image");
        assert_eq!(tool_subject(&tool), "attachment 2");
        let details: serde_json::Value = serde_json::from_str(&display_arguments(&tool)).unwrap();
        assert_eq!(details["ledger_index"], 7);
        assert_eq!(details["source_id"], "sha256:identity");
        assert_eq!(details["attachment_index"], 2);

        tool.principal_kind = ToolPrincipalKindView::Mcp;
        tool.principal_id = "other/tool".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
    }

    #[test]
    fn lsp_arguments_display_version_metadata_and_hide_historical_snapshot() {
        let mut tool = ToolView {
            turn_id: TurnId::new("lsp-display-turn").unwrap(),
            attempt_id: ModelAttemptId::new("lsp-display-attempt").unwrap(),
            tool_call_id: ToolCallId::new("lsp-display-call").unwrap(),
            intent_digest: "sha256:lsp-display".to_owned(),
            principal_kind: ToolPrincipalKindView::Lsp,
            principal_id: "python".to_owned(),
            operation: "lsp.definition.v1".to_owned(),
            arguments: serde_json::json!({"query":"definition", "document":{
                "path":"main.py", "size_bytes":42, "read_version":"file-version"
            }})
            .to_string(),
            resources: vec!["workspace:main.py".to_owned()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };
        let displayed = super::display_arguments(&tool);
        assert!(matches!(&displayed, std::borrow::Cow::Borrowed(_)));
        assert_eq!(displayed.as_ref(), tool.arguments);

        tool.operation = "lsp.hover.v1".to_owned();
        assert_eq!(operation_label(&tool), "Hover");
        assert_eq!(tool_subject(&tool), "main.py");

        tool.arguments = serde_json::json!({"query":"definition", "document":{
            "path":"main.py", "text":"历史正文😀"
        }})
        .to_string();
        let displayed: serde_json::Value =
            serde_json::from_str(&super::display_arguments(&tool)).unwrap();
        assert!(displayed["document"].get("text").is_none());
        assert_eq!(displayed["document"]["snapshot_bytes"], "历史正文😀".len());
        assert!(tool.arguments.contains("历史正文😀"));
    }

    #[test]
    fn reference_activity_titles_show_operations_and_relative_targets() {
        let mut tool = ToolView {
            turn_id: TurnId::new("reference-activity-turn").unwrap(),
            attempt_id: ModelAttemptId::new("reference-activity-attempt").unwrap(),
            tool_call_id: ToolCallId::new("reference-activity-call").unwrap(),
            intent_digest: "sha256:reference-activity".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: String::new(),
            arguments: String::new(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };
        let scope_digest = "0".repeat(64);
        for (operation, arguments, label, subject) in [
            (
                crate::tools::REFERENCE_READ_OPERATION,
                r#"{"schema_version":1,"reference":"library","path":"docs/guide.md","line_start":1,"line_count":200}"#,
                "Read",
                "library:docs/guide.md",
            ),
            (
                crate::tools::REFERENCE_READ_OPERATION,
                r#"{"schema_version":1,"reference":"examples","path":"docs/guide.md","line_start":1,"line_count":200}"#,
                "Read",
                "examples:docs/guide.md",
            ),
            (
                crate::tools::REFERENCE_LIST_OPERATION,
                r#"{"schema_version":1,"reference":"library","path":null}"#,
                "List",
                "library:.",
            ),
            (
                crate::tools::REFERENCE_LIST_OPERATION,
                r#"{"schema_version":1,"reference":"library","path":"docs"}"#,
                "List",
                "library:docs",
            ),
            (
                crate::tools::REFERENCE_GLOB_OPERATION,
                r#"{"schema_version":1,"reference":"library","pattern":"**/*.rs","path":null}"#,
                "Glob",
                "**/*.rs in library:.",
            ),
            (
                crate::tools::REFERENCE_GLOB_OPERATION,
                r#"{"schema_version":1,"reference":"library","pattern":"**/*.rs","path":"src"}"#,
                "Glob",
                "**/*.rs in library:src",
            ),
            (
                crate::tools::REFERENCE_SEARCH_OPERATION,
                r#"{"schema_version":1,"reference":"library","pattern":"TODO","path":null,"include":null}"#,
                "Search",
                "TODO in library:.",
            ),
            (
                crate::tools::REFERENCE_SEARCH_OPERATION,
                r#"{"schema_version":1,"reference":"library","pattern":"TODO","path":"src","include":"*.rs"}"#,
                "Search",
                "TODO in library:src (include *.rs)",
            ),
            (
                crate::WORKSPACE_GLOB_OPERATION,
                r#"{"schema_version":1,"pattern":"**/*.rs","path":null,"workspace_id":"primary"}"#,
                "Glob",
                "**/*.rs",
            ),
            (
                crate::WORKSPACE_SEARCH_OPERATION,
                r#"{"schema_version":1,"pattern":"TODO","path":null,"include":"*.rs","workspace_id":"primary"}"#,
                "Search",
                "TODO (include *.rs)",
            ),
        ] {
            let value: serde_json::Value = serde_json::from_str(arguments).unwrap();
            let path = value["path"].as_str().unwrap_or(".");
            tool.operation = operation.to_owned();
            tool.arguments = arguments.to_owned();
            tool.resources = vec![if let Some(access) = operation.strip_prefix("reference.") {
                let reference = value["reference"].as_str().unwrap();
                format!("reference:{reference}:sha256:{scope_digest}:{path}:{access}")
            } else {
                let access = operation.strip_prefix("workspace.").unwrap();
                format!("workspace:primary:{path}:{access}")
            }];
            assert_eq!(operation_label(&tool), label, "{operation} {arguments}");
            assert_eq!(tool_subject(&tool), subject, "{operation} {arguments}");
        }
    }

    #[test]
    fn managed_delete_results_are_labeled_as_deletion() {
        let tool = ToolView {
            turn_id: TurnId::new("delete-result-turn").unwrap(),
            attempt_id: ModelAttemptId::new("delete-result-attempt").unwrap(),
            tool_call_id: ToolCallId::new("delete-result-call").unwrap(),
            intent_digest: "sha256:delete-result".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1.to_owned(),
            arguments: "".to_owned(),
            resources: vec!["workspace:tool-output-workspace:image.bin:managed-delete".to_owned()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };

        assert_eq!(operation_label(&tool), "Delete");
        assert_eq!(tool_subject(&tool), "tool-output-workspace:image.bin");
    }

    #[test]
    fn coding_output_read_activity_shows_stream_and_offset_without_hiding_identity() {
        let mut tool = ToolView {
            turn_id: TurnId::new("coding-output-activity-turn").unwrap(),
            attempt_id: ModelAttemptId::new("coding-output-activity-attempt").unwrap(),
            tool_call_id: ToolCallId::new("coding-output-activity-call").unwrap(),
            intent_digest: "sha256:coding-output-activity".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::coding_child::CODING_OUTPUT_READ_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "parent_attempt_id": "parent-attempt",
                "parent_effect_id": "parent-effect",
                "attempt_id": "check-attempt",
                "effect_id": "check-effect",
                "stream": "stderr",
                "offset": 51200,
                "max_bytes": 8192
            })
            .to_string(),
            resources: vec!["coding-check-output:parent-attempt:parent-effect:check-attempt:check-effect:stderr".to_owned()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Running,
            outcome: None,
        };
        assert_eq!(operation_label(&tool), "Read coding output");
        assert_eq!(tool_subject(&tool), "stderr from offset 51200");
        assert_eq!(super::display_arguments(&tool).as_ref(), tool.arguments);
        assert!(!super::is_output_read(&tool));

        tool.operation = crate::PROCESS_OUTPUT_READ_OPERATION.to_owned();
        assert_eq!(operation_label(&tool), "Read output");
        assert_eq!(tool_subject(&tool), "stderr from offset 51200");
        assert!(super::is_output_read(&tool));

        tool.operation = crate::coding_child::CODING_OUTPUT_READ_OPERATION.to_owned();
        tool.principal_id = "other".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert_eq!(tool_subject(&tool), tool.resources[0]);
    }

    #[test]
    fn coding_check_read_activity_shows_index_and_offset_with_full_arguments() {
        let mut tool = ToolView {
            turn_id: TurnId::new("coding-check-activity-turn").unwrap(),
            attempt_id: ModelAttemptId::new("coding-check-activity-attempt").unwrap(),
            tool_call_id: ToolCallId::new("coding-check-activity-call").unwrap(),
            intent_digest: "sha256:coding-check-activity".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::coding_child::CODING_CHECK_READ_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "parent_attempt_id": "long-parent-attempt",
                "parent_effect_id": "long-parent-effect",
                "check_index": 8,
                "byte_offset": 51200,
                "byte_count": 8192
            })
            .to_string(),
            resources: vec!["coding-check-record:long-parent-attempt:long-parent-effect:8".into()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Running,
            outcome: None,
        };
        assert_eq!(operation_label(&tool), "Read coding check");
        assert_eq!(tool_subject(&tool), "check 9 · from byte 51200");
        assert_eq!(super::display_arguments(&tool).as_ref(), tool.arguments);
        tool.principal_id = "other".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert_eq!(tool_subject(&tool), tool.resources[0]);
    }

    #[test]
    fn provider_output_read_activity_shows_offset_and_keeps_original_identity() {
        let mut tool = ToolView {
            turn_id: TurnId::new("provider-output-activity-turn").unwrap(),
            attempt_id: ModelAttemptId::new("provider-output-activity-attempt").unwrap(),
            tool_call_id: ToolCallId::new("provider-output-activity-call").unwrap(),
            intent_digest: "sha256:provider-output-activity".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::tools::PROVIDER_OUTPUT_READ_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "attempt_id": "original-attempt",
                "assistant_item_id": "original-item",
                "byte_offset": 512,
                "byte_count": 4096
            })
            .to_string(),
            resources: vec!["provider_output:[\"original-attempt\",\"original-item\"]".into()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Running,
            outcome: None,
        };
        assert_eq!(operation_label(&tool), "Read unfinished output");
        assert_eq!(tool_subject(&tool), "from byte 512");
        assert_eq!(super::display_arguments(&tool).as_ref(), tool.arguments);
        tool.principal_id = "other".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert_eq!(tool_subject(&tool), tool.resources[0]);
    }

    #[test]
    fn coding_child_follow_up_subject_shows_the_child_and_task() {
        let tool = ToolView {
            turn_id: TurnId::new("coding-follow-up-render-turn").unwrap(),
            attempt_id: ModelAttemptId::new("coding-follow-up-render-attempt").unwrap(),
            tool_call_id: ToolCallId::new("coding-follow-up-render-call").unwrap(),
            intent_digest: "sha256:coding-follow-up-render".to_owned(),
            principal_kind: ToolPrincipalKindView::RuntimeSubagent,
            principal_id: "coding".to_owned(),
            operation: crate::coding_child::CODING_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "schema_version": 1,
                "child_session_id": "coding-0123456789abcdef01234567",
                "task": "Continue the first result and add a missing example.",
                "acceptance": "Keep the existing result and verify the example.",
                "scope": "foreground Build-only coding child in shared Workspace",
                "max_model_requests": crate::coding_child::MAX_CODING_CHILD_REQUESTS,
                "timeout_ms": crate::coding_child::CODING_CHILD_TIMEOUT.as_millis(),
                "depth": 1
            })
            .to_string(),
            resources: vec!["workspace:read-write".to_owned()],
            egress_destinations: vec!["https://fixture.invalid".to_owned()],
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Pending,
            outcome: None,
        };

        assert_eq!(operation_label(&tool), "Coding child");
        assert_eq!(
            tool_subject(&tool),
            "coding-0123456789abcdef01234567 · Continue the first result and add a missing example."
        );
    }

    #[test]
    fn background_coding_activity_is_short_and_keeps_identity_in_details() {
        let task = format!("Implement the worker\n{}", "detail ".repeat(100));
        let mut tool = ToolView {
            turn_id: TurnId::new("coding-background-render-turn").unwrap(),
            attempt_id: ModelAttemptId::new("coding-background-render-attempt").unwrap(),
            tool_call_id: ToolCallId::new("coding-background-render-call").unwrap(),
            intent_digest: "sha256:coding-background-render".to_owned(),
            principal_kind: ToolPrincipalKindView::RuntimeSubagent,
            principal_id: "coding".to_owned(),
            operation: crate::coding_child::CODING_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "background": true,
                "child_session_id": "coding-0123456789abcdef01234567",
                "task": task,
                "acceptance": "Run the checks"
            })
            .to_string(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Pending,
            outcome: None,
        };
        assert_eq!(operation_label(&tool), "Start coding task");
        let subject = tool_subject(&tool);
        assert!(subject.starts_with("Implement the worker detail"));
        assert!(subject.ends_with('…'));
        assert!(subject.chars().count() <= 81);
        let details: serde_json::Value = serde_json::from_str(&display_arguments(&tool)).unwrap();
        assert_eq!(details["task"], task);
        assert_eq!(
            details["child_session_id"],
            "coding-0123456789abcdef01234567"
        );

        for (operation, label) in [
            ("agent.coding.status", "Coding status"),
            ("agent.coding.wait", "Wait for coding task"),
            ("agent.coding.stop", "Stop coding task"),
        ] {
            tool.operation = operation.to_owned();
            tool.arguments =
                serde_json::json!({"task_id": "coding-task-0123456789abcdef01234567"}).to_string();
            assert_eq!(operation_label(&tool), label);
            assert_eq!(tool_subject(&tool), "coding-task-0123456789abcdef01234567");
        }
        tool.operation = crate::coding_child::CODING_RELEASE_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "child_session_id": "coding-0123456789abcdef01234567"
        })
        .to_string();
        assert_eq!(operation_label(&tool), "Release coding workspace");
        assert_eq!(tool_subject(&tool), "coding-0123456789abcdef01234567");
        tool.operation = crate::coding_child::CODING_CHANGES_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "task_id": "coding-task-0123456789abcdef01234567",
            "path": "pricing/refund.py",
            "byte_offset": 4096,
            "byte_count": 4096,
            "diff_version": "sha256:fixture"
        })
        .to_string();
        assert_eq!(operation_label(&tool), "Inspect coding changes");
        assert_eq!(tool_subject(&tool), "pricing/refund.py · from byte 4096");
        tool.arguments = serde_json::json!({
            "task_id": "coding-task-0123456789abcdef01234567"
        })
        .to_string();
        assert_eq!(tool_subject(&tool), "changed files");
    }

    #[test]
    fn successful_wait_distinguishes_child_failure_and_guidance_receipts() {
        let mut tool = ToolView {
            turn_id: TurnId::new("turn").unwrap(),
            attempt_id: ModelAttemptId::new("attempt").unwrap(),
            tool_call_id: ToolCallId::new("call").unwrap(),
            intent_digest: "sha256:wait".to_owned(),
            principal_kind: ToolPrincipalKindView::RuntimeSubagent,
            principal_id: "research".to_owned(),
            operation: crate::research::RESEARCH_WAIT_OPERATION.to_owned(),
            arguments: r#"{"task_id":"research-task-1"}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };
        let observed = |json: &str| {
            Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id: EffectId::new("observed").unwrap(),
                    outcome: EffectOutcome::Applied,
                    result: Some(
                        ToolResult::json(
                            json,
                            ToolResultSensitivity::Workspace,
                            ToolResultInjectionBoundary::UntrustedExternal,
                        )
                        .unwrap(),
                    ),
                },
            ))
        };
        tool.outcome = observed(r#"{"state":"failed","summary":"private details"}"#);
        assert_eq!(operation_label(&tool), "Wait for research");
        assert_eq!(
            tool_subject(&tool),
            "Research task failed · research-task-1"
        );
        tool.principal_id = "coding".to_owned();
        tool.arguments = r#"{"task_id":"coding-task-1"}"#.to_owned();
        tool.operation = crate::coding_child::CODING_STEER_OPERATION.to_owned();
        tool.outcome = observed(r#"{"delivery":"queued","durable":false}"#);
        assert_eq!(tool_subject(&tool), "Guidance queued · coding-task-1");
        tool.operation = crate::coding_child::CODING_STATUS_OPERATION.to_owned();
        tool.outcome =
            observed(r#"{"state":"completed","guidance":{"delivery":"accepted","durable":true}}"#);
        assert_eq!(
            tool_subject(&tool),
            "Coding task completed · Guidance accepted · coding-task-1"
        );
    }

    #[test]
    fn terminal_input_row_names_the_task_without_echoing_input_characters() {
        let tool = ToolView {
            turn_id: TurnId::new("terminal-input-turn").unwrap(),
            attempt_id: ModelAttemptId::new("terminal-input-attempt").unwrap(),
            tool_call_id: ToolCallId::new("terminal-input-call").unwrap(),
            intent_digest: "sha256:terminal-input".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::tools::PROCESS_TASK_WRITE_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "schema_version": 1,
                "task_id": "terminal-task",
                "chars": "secret confirmation value"
            })
            .to_string(),
            resources: vec!["process_task:terminal-task:stdin".to_owned()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };

        assert_eq!(operation_label(&tool), "Terminal input");
        assert_eq!(tool_subject(&tool), "terminal-task");
        assert!(!tool_subject(&tool).contains("secret"));
    }

    #[test]
    fn managed_move_results_display_both_paths_including_local_rewind() {
        let mut tool = ToolView {
            turn_id: TurnId::new("move-result-turn").unwrap(),
            attempt_id: ModelAttemptId::new("move-result-attempt").unwrap(),
            tool_call_id: ToolCallId::new("move-result-call").unwrap(),
            intent_digest: "sha256:move-result".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID.to_owned(),
            operation: codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1.to_owned(),
            arguments: String::new(),
            resources: vec![
                "workspace:tool-output-workspace:renamed.txt:managed-move-source".to_owned(),
                "workspace:tool-output-workspace:original.txt:managed-move-destination".to_owned(),
            ],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };

        assert_eq!(operation_label(&tool), "Rewind");
        assert_eq!(
            tool_subject(&tool),
            "tool-output-workspace:renamed.txt → tool-output-workspace:original.txt"
        );
        tool.principal_id = BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned();
        assert_eq!(operation_label(&tool), "Move");
        assert_eq!(
            tool_subject(&tool),
            "tool-output-workspace:renamed.txt → tool-output-workspace:original.txt"
        );
    }

    #[test]
    fn preview_handles_failed_background_start_without_foreground_stream_fields() {
        let effect_id = EffectId::new("background-start-failed-effect").unwrap();
        let result = ToolResult::json(
            r#"{"schema_version":1,"operation":"process.run","task_id":"task-start-failed","state":"failed","ready":false,"termination":"not_started","exit_code":null,"sandbox":"strong","filesystem":"workspace_read_write","network":"denied","error":"start_failed","detail":"background process did not start: cwd is missing"}"#,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let tool = ToolView {
            turn_id: TurnId::new("background-start-failed-turn").unwrap(),
            attempt_id: ModelAttemptId::new("background-start-failed-attempt").unwrap(),
            tool_call_id: ToolCallId::new("background-start-failed-call").unwrap(),
            intent_digest: "sha256:background-start-failed".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::PROCESS_RUN_OPERATION.to_owned(),
            arguments: r#"{"argv":["/bin/sh","watcher.sh"],"background":true}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::ManualRecovery,
            }],
            approval: None,
            state: ToolViewState::Failed,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Failed,
                    result: Some(result),
                },
            )),
        };
        assert_eq!(
            preview(&tool),
            [
                "background task task-start-failed · failed",
                "error: start_failed",
                "detail: background process did not start: cwd is missing",
            ]
        );
    }

    #[test]
    fn web_preview_distinguishes_new_fetch_from_saved_page_and_uses_actual_range() {
        let effect_id = EffectId::new("fetch-effect").unwrap();
        let mut tool = ToolView {
            turn_id: TurnId::new("web-turn").unwrap(),
            attempt_id: ModelAttemptId::new("fetch-attempt").unwrap(),
            tool_call_id: ToolCallId::new("web-call").unwrap(),
            intent_digest: "sha256:web-preview".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::tools::WEB_FETCH_OPERATION.to_owned(),
            arguments: r#"{"url":"https://example.com/docs"}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::ManualRecovery,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: None,
                },
            )),
        };
        let set_text = |tool: &mut ToolView, text: String| {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.result = Some(
                ToolResult::text(
                    text,
                    ToolResultSensitivity::Public,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )
                .unwrap(),
            );
        };
        let document = crate::web_fetch::FetchedDocument {
            url: "https://example.com/docs".to_owned(),
            status: 200,
            mime: "text/html".to_owned(),
            retrieved_at_unix_ms: 42,
            is_html: true,
            text: "first page\nsource_available: false\nbyte_offset: 999\neof: true".to_owned(),
        };
        set_text(
            &mut tool,
            document.render_preview(
                None,
                "source_available: true\nsource_attempt_id: \"fetch-attempt\"\nsource_effect_id: \"fetch-effect\"\n",
                true,
            ).unwrap(),
        );
        assert_eq!(operation_label(&tool), "Fetch page");
        assert_eq!(tool_subject(&tool), "https://example.com/docs");
        assert_eq!(preview(&tool), ["Fetched page · saved for later reading"]);
        tool.principal_kind = ToolPrincipalKindView::Mcp;
        assert_eq!(operation_label(&tool), "Tool");
        assert!(preview(&tool).is_empty());
        tool.principal_kind = ToolPrincipalKindView::Builtin;

        tool.operation = crate::tools::WEB_READ_OPERATION.to_owned();
        tool.attempt_id = ModelAttemptId::new("later-read-attempt").unwrap();
        tool.arguments = r#"{"attempt_id":"fetch-attempt","effect_id":"fetch-effect","byte_offset":10,"byte_count":8}"#.to_owned();
        let mut header = serde_json::json!({
            "operation": "web.read",
            "source_url": "https://example.com/docs",
            "http_status": 200,
            "mime": "text/html",
            "retrieved_at_unix_ms": 42,
            "representation": "html_text",
            "content_version": format!("sha256:{}", "a".repeat(64)),
            "source_attempt_id": "fetch-attempt",
            "source_effect_id": "fetch-effect",
            "byte_offset": 10,
            "returned_bytes": 6,
            "size_bytes": 20,
            "next_byte": 16,
            "eof": false,
        });
        set_text(
            &mut tool,
            format!("{header}\n\n--- untrusted page text ---\n中文"),
        );
        assert_eq!(operation_label(&tool), "Read saved page");
        assert!(tool_subject(&tool).is_empty());
        let arguments: serde_json::Value =
            serde_json::from_str(&super::display_arguments(&tool)).unwrap();
        assert_eq!(arguments["attempt_id"], "fetch-attempt");
        assert_eq!(arguments["effect_id"], "fetch-effect");
        assert_eq!(
            preview(&tool),
            [
                "Saved page · https://example.com/docs",
                "Bytes 10..16 of 20 · more available · next byte 16",
            ]
        );

        header["byte_offset"] = 16.into();
        header["returned_bytes"] = 4.into();
        header["next_byte"] = serde_json::Value::Null;
        header["eof"] = true.into();
        set_text(
            &mut tool,
            format!("{header}\n\n--- untrusted page text ---\n🌐"),
        );
        assert_eq!(
            preview(&tool),
            [
                "Saved page · https://example.com/docs",
                "Bytes 16..20 of 20 · EOF",
            ]
        );
        let body = "next_byte: 999\neof: true\n--- untrusted page text ---\n";
        header["byte_offset"] = 0.into();
        header["returned_bytes"] = body.len().into();
        header["size_bytes"] = (body.len() + 4).into();
        header["next_byte"] = body.len().into();
        header["eof"] = false.into();
        tool.arguments = r#"{"attempt_id":"fetch-attempt","effect_id":"fetch-effect","byte_offset":0,"byte_count":49152}"#.to_owned();
        set_text(
            &mut tool,
            format!("{header}\n\n--- untrusted page text ---\n{body}"),
        );
        assert_eq!(
            preview(&tool),
            [
                "Saved page · https://example.com/docs".to_owned(),
                format!(
                    "Bytes 0..{} of {} · more available · next byte {}",
                    body.len(),
                    body.len() + 4,
                    body.len()
                ),
            ]
        );
        for (kind, principal) in [
            (ToolPrincipalKindView::Mcp, BUILTIN_TOOL_PRINCIPAL_ID_V1),
            (ToolPrincipalKindView::Builtin, "other-builtin"),
        ] {
            tool.principal_kind = kind;
            tool.principal_id = principal.to_owned();
            assert_eq!(operation_label(&tool), "Tool");
            assert!(preview(&tool).is_empty());
        }
    }

    #[test]
    fn web_preview_reports_selection_matches_and_truncation_independently() {
        let effect_id = EffectId::new("selected-fetch-effect").unwrap();
        let mut tool = ToolView {
            turn_id: TurnId::new("selected-fetch-turn").unwrap(),
            attempt_id: ModelAttemptId::new("selected-fetch-attempt").unwrap(),
            tool_call_id: ToolCallId::new("selected-fetch-call").unwrap(),
            intent_digest: "sha256:selected-fetch".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::tools::WEB_FETCH_OPERATION.to_owned(),
            arguments: r#"{"url":"https://example.com/long"}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::ManualRecovery,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: None,
        };
        let document = crate::web_fetch::FetchedDocument {
            url: "https://example.com/long".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 42,
            is_html: false,
            text: format!("{}tail-selection-marker!", "x".repeat(70_000)),
        };
        for (query, selection_note, truncated) in [
            (
                "tail-selection-marker!",
                "Selected preview · 1 matching line",
                true,
            ),
            (
                "absent-marker",
                "Selected preview · no matching lines",
                false,
            ),
        ] {
            tool.arguments =
                serde_json::json!({"url": document.url, "select": [query]}).to_string();
            let content = document
                .render_preview(Some(&[query.to_owned()]), "source_available: true\n", true)
                .unwrap();
            let (header, body) = content
                .split_once("\n\n--- untrusted page text ---\n")
                .unwrap();
            assert!(header.contains("selection_applied: true"));
            assert!(header.contains(&format!("text_truncated: {truncated}")));
            assert_eq!(
                body.contains("tail-selection-marker!"),
                query == "tail-selection-marker!"
            );
            assert_eq!(
                body.contains("line 1, byte_offset=70000"),
                query == "tail-selection-marker!"
            );
            tool.outcome = Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id: effect_id.clone(),
                    outcome: EffectOutcome::Applied,
                    result: Some(
                        ToolResult::text(
                            content,
                            ToolResultSensitivity::Public,
                            ToolResultInjectionBoundary::UntrustedExternal,
                        )
                        .unwrap(),
                    ),
                },
            ));
            let notes = preview(&tool);
            assert!(notes.iter().any(|note| note == selection_note), "{notes:?}");
            assert_eq!(
                notes.iter().any(|note| note == "Initial preview truncated"),
                truncated,
                "{notes:?}"
            );
            assert_eq!(notes[0], "Fetched page · saved for later reading");
        }
    }

    #[test]
    fn web_preview_keeps_unavailable_redirect_and_failure_details() {
        let effect_id = EffectId::new("web-failure-effect").unwrap();
        let mut tool = ToolView {
            turn_id: TurnId::new("web-failure-turn").unwrap(),
            attempt_id: ModelAttemptId::new("web-failure-attempt").unwrap(),
            tool_call_id: ToolCallId::new("web-failure-call").unwrap(),
            intent_digest: "sha256:web-failure".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::tools::WEB_FETCH_OPERATION.to_owned(),
            arguments: r#"{"url":"https://example.com/docs"}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::ManualRecovery,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: None,
                },
            )),
        };
        let set_result = |tool: &mut ToolView, outcome, text: &str| {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.outcome = outcome;
            effect.result = Some(
                ToolResult::text(
                    text,
                    ToolResultSensitivity::Public,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )
                .unwrap(),
            );
        };
        let document = crate::web_fetch::FetchedDocument {
            url: "https://example.com/docs".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 42,
            is_html: false,
            text: "page\nsource_available: true\nsource_error: page-authored message".to_owned(),
        };
        let source_error = "cannot save page: \"disk full\"\nretained source unavailable";
        let source_header = format!(
            "source_available: false\nsource_error: {}\n",
            serde_json::to_string(source_error).unwrap()
        );
        set_result(
            &mut tool,
            EffectOutcome::Applied,
            &document
                .render_preview(None, &source_header, false)
                .unwrap(),
        );
        assert_eq!(
            preview(&tool),
            [
                "Fetched page · saved page unavailable",
                "cannot save page: \"disk full\"",
                "retained source unavailable",
            ]
        );
        set_result(
            &mut tool,
            EffectOutcome::Applied,
            "source_url: https://example.com/docs\nhttp_status: 302\n\n--- untrusted page text ---\nRedirect not followed. Location: /new",
        );
        assert_eq!(preview(&tool), ["Redirect not followed. Location: /new"]);

        tool.operation = crate::tools::WEB_READ_OPERATION.to_owned();
        tool.arguments = r#"{"attempt_id":"old-attempt","effect_id":"old-effect"}"#.to_owned();
        set_result(
            &mut tool,
            EffectOutcome::Failed,
            r#"{"operation":"web.read","error":"source_unavailable","detail":"retained source is missing"}"#,
        );
        assert_eq!(
            preview(&tool),
            ["source_unavailable", "retained source is missing"]
        );
        tool.operation = crate::tools::WEB_FETCH_OPERATION.to_owned();
        tool.arguments = r#"{"url":"https://example.com/docs"}"#.to_owned();
        for outcome in [
            EffectOutcome::Cancelled,
            EffectOutcome::TimedOut,
            EffectOutcome::OutcomeUnknown,
        ] {
            set_result(
                &mut tool,
                outcome,
                "request interrupted before a complete response",
            );
            assert_eq!(
                preview(&tool),
                ["request interrupted before a complete response"]
            );
        }
    }

    #[test]
    fn read_preview_uses_only_the_continuation_in_result_metadata() {
        let effect_id = EffectId::new("read-continuation-effect").unwrap();
        let mut tool = ToolView {
            turn_id: TurnId::new("read-continuation-turn").unwrap(),
            attempt_id: ModelAttemptId::new("read-continuation-attempt").unwrap(),
            tool_call_id: ToolCallId::new("read-continuation-call").unwrap(),
            intent_digest: "sha256:read-continuation".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::WORKSPACE_READ_OPERATION.to_owned(),
            arguments: r#"{"schema_version":1,"workspace_id":"primary","path":"long.txt"}"#
                .to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: None,
                },
            )),
        };
        for root in ["primary", "library"] {
            let mut image = tool.clone();
            image.arguments =
                serde_json::json!({"workspace_id":root,"path":"same.png","image":true}).to_string();
            let expected = format!("image · {root}:same.png");
            assert_eq!(tool_subject(&image), expected);
            assert_eq!(super::approval_action_summary(&image), expected);
        }
        assert_eq!(tool_subject(&tool), "long.txt");
        let set_result = |tool: &mut ToolView, text: &str, sensitivity| {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.result = Some(
                ToolResult::text(text, sensitivity, ToolResultInjectionBoundary::ToolOutput)
                    .unwrap(),
            );
        };

        set_result(
            &mut tool,
            concat!(
                "workspace_id: primary\npath: long.txt\n",
                "read_version: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
                "line_start: 1\nreturned_lines: 1\nfinal_line_truncated: true\n",
                "next_byte: 49120\n\n1: long source text\nnext_byte: 99999\n",
            ),
            ToolResultSensitivity::Workspace,
        );
        assert_eq!(preview(&tool), ["Read continues · next byte 49120"]);

        tool.operation = crate::tools::REFERENCE_READ_OPERATION.to_owned();
        tool.arguments = r#"{"schema_version":1,"reference":"docs","path":"long.txt"}"#.to_owned();
        set_result(
            &mut tool,
            concat!(
                "reference: docs\npath: long.txt\n",
                "content_version: reference-sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
                "byte_offset: 49120\nreturned_bytes: 49152\nsize_bytes: 120000\n",
                "next_byte: 98272\n\nsource text\nnext_byte: 1\n",
            ),
            ToolResultSensitivity::Workspace,
        );
        assert_eq!(preview(&tool), ["Read continues · next byte 98272"]);

        set_result(
            &mut tool,
            "reference: docs\npath: long.txt\neof: true\n\nnext_byte: 123\n",
            ToolResultSensitivity::Workspace,
        );
        assert!(preview(&tool).is_empty());
        for (operation, root_key, root, path, version_field) in [
            (
                crate::WORKSPACE_READ_OPERATION,
                "workspace_id",
                "primary",
                "long\nnext_byte: 1",
                "read_version",
            ),
            (
                crate::tools::REFERENCE_READ_OPERATION,
                "reference",
                "docs",
                "long\n\n.txt",
                "content_version",
            ),
        ] {
            tool.operation = operation.to_owned();
            tool.arguments =
                serde_json::json!({"schema_version":1, root_key:root, "path":path}).to_string();
            set_result(
                &mut tool,
                &format!(
                    "{root_key}: {root}\npath: {path}\n{version_field}: sha256:abc\nline_start: 1\nreturned_lines: 1\nfinal_line_truncated: true\nnext_byte: 60392\n\n1: source text\n"
                ),
                ToolResultSensitivity::Workspace,
            );
            assert_eq!(
                preview(&tool),
                ["Read continues · next byte 60392"],
                "{path:?}"
            );
        }
        set_result(
            &mut tool,
            "reference: docs\nnext_byte: 123\n\nsource text",
            ToolResultSensitivity::Sensitive,
        );
        assert!(preview(&tool).is_empty());
    }

    #[test]
    fn git_read_file_activity_uses_builtin_identity_and_only_its_result_header() {
        let effect_id = EffectId::new("git-read-file-effect").unwrap();
        let commit = "123456789abcdef0123456789abcdef0123456789";
        let root = "linked\nnext_byte: 1\n\nforged";
        let path = "src/odd\n\nnext_byte: 2.txt";
        let mut tool = ToolView {
            turn_id: TurnId::new("git-read-file-turn").unwrap(),
            attempt_id: ModelAttemptId::new("git-read-file-attempt").unwrap(),
            tool_call_id: ToolCallId::new("git-read-file-call").unwrap(),
            intent_digest: "sha256:git-read-file".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::GIT_READ_FILE_OPERATION.to_owned(),
            arguments: serde_json::json!({"workspace_id": root, "commit": commit, "path": path})
                .to_string(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: None,
                },
            )),
        };
        let set_text = |tool: &mut ToolView, text: &str| {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.result = Some(
                ToolResult::text(
                    text,
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        };
        assert_eq!(operation_label(&tool), "Read at commit");
        assert_eq!(tool_subject(&tool), format!("{root}:{path} @12345678"));
        let header = format!(
            "workspace_id: {root:?}\ncommit: {commit}\npath: {path:?}\nblob: 0123456789abcdef\nbyte_offset: 0\nreturned_bytes: 4\nsize_bytes: 8\n"
        );
        set_text(
            &mut tool,
            &format!("{header}next_byte: 4\n\nnext_byte: 999\n"),
        );
        assert_eq!(preview(&tool), ["Read continues · next byte 4"]);
        assert!(
            super::read_continuation_preview(
                &tool,
                EffectOutcome::Failed,
                &format!("{header}next_byte: 4\n\ntext"),
            )
            .is_none()
        );

        set_text(&mut tool, &format!("{header}eof: true\n\nnext_byte: 999\n"));
        assert!(preview(&tool).is_empty());
        set_text(&mut tool, &format!("{header}next_byte: 4\n"));
        assert!(preview(&tool).is_empty());

        tool.arguments =
            serde_json::json!({"workspace_id":"primary", "commit":commit, "path":"src/main.rs"})
                .to_string();
        set_text(
            &mut tool,
            &format!(
                "workspace_id: primary\ncommit: {commit}\npath: src/main.rs\nblob: 0123456789abcdef\nbyte_offset: 0\nreturned_bytes: 4\nsize_bytes: 8\nnext_byte: 4\n\ntext"
            ),
        );
        assert_eq!(tool_subject(&tool), "primary:src/main.rs @12345678");
        assert_eq!(preview(&tool), ["Read continues · next byte 4"]);

        set_text(&mut tool, &format!("{header}next_byte: 4\n\ntext"));
        tool.principal_id = "another-builtin".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert!(preview(&tool).is_empty());

        tool.principal_kind = ToolPrincipalKindView::Mcp;
        tool.principal_id = "other/tool".to_owned();
        tool.arguments = r#"{"unrelated":"value"}"#.to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert!(tool_subject(&tool).is_empty());
        assert!(preview(&tool).is_empty());
    }

    #[test]
    fn git_diff_preview_shows_successful_page_metadata_and_preserves_failures_and_gaps() {
        let effect_id = EffectId::new("git-diff-page-effect").unwrap();
        let workspace_id = "primary\nbyte_offset: 999\n\nforged";
        let mut tool = ToolView {
            turn_id: TurnId::new("git-diff-page-turn").unwrap(),
            attempt_id: ModelAttemptId::new("git-diff-page-attempt").unwrap(),
            tool_call_id: ToolCallId::new("git-diff-page-call").unwrap(),
            intent_digest: "sha256:git-diff-page".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::GIT_DIFF_OPERATION.to_owned(),
            arguments: serde_json::json!({"workspace_id": workspace_id, "staged": false})
                .to_string(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: None,
                },
            )),
        };
        let set_text = |tool: &mut ToolView, text: &str, sensitivity| {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.result = Some(
                ToolResult::text(text, sensitivity, ToolResultInjectionBoundary::ToolOutput)
                    .unwrap(),
            );
        };

        let page = format!(
            "workspace_id: {workspace_id}\noperation: git.diff\nbyte_offset: 100\nreturned_bytes: 20\nsize_bytes: 200\nnext_byte: 120\nutf8_replacements: 2\n\nstdout:\nnext_byte: 1\neof: true\n\nstderr:\n"
        );
        set_text(&mut tool, &page, ToolResultSensitivity::Workspace);
        assert_eq!(
            preview(&tool),
            [
                "Diff bytes 100..120 of 200 · more available · next byte 120",
                "2 invalid UTF-8 sequence(s) replaced",
            ]
        );

        let saved = page.replacen(
            "operation: git.diff\n",
            "operation: git.diff\noutput_source: captured\n",
            1,
        );
        set_text(&mut tool, &saved, ToolResultSensitivity::Workspace);
        assert_eq!(
            preview(&tool),
            [
                "Saved diff bytes 100..120 of 200 · more available · next byte 120",
                "Reading the original observation",
                "2 invalid UTF-8 sequence(s) replaced",
            ]
        );

        let eof = format!(
            "workspace_id: {workspace_id}\noperation: git.diff\nbyte_offset: 200\nreturned_bytes: 0\nsize_bytes: 200\neof: true\nutf8_replacements: 0\n\nstdout:\n\n\nstderr:\n"
        );
        set_text(&mut tool, &eof, ToolResultSensitivity::Workspace);
        assert_eq!(preview(&tool), ["Diff bytes 200..200 of 200 · EOF"]);

        set_text(&mut tool, &page, ToolResultSensitivity::Sensitive);
        assert!(preview(&tool).is_empty());

        let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
            unreachable!();
        };
        effect.outcome = EffectOutcome::Failed;
        effect.result = Some(
            ToolResult::json(
                r#"{"error":"version_changed"}"#,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap(),
        );
        assert_eq!(preview(&tool), ["version_changed"]);

        tool.arguments = r#"{"workspace_id":"primary","staged":false}"#.to_owned();
        set_text(
            &mut tool,
            concat!(
                "workspace_id: primary\ndiff_capture: incomplete_output\n",
                "operation: git.diff\noperation_access: read_only\n",
                "termination: exited\nexit_code: Some(0)\n",
                "stdout_capture_end: drain_deadline\nstderr_capture_end: eof\n",
                "stdout_truncated: false\nstdout_omitted_bytes: 0\n",
                "stderr_truncated: false\nstderr_omitted_bytes: 0\n\n",
                "stdout:\npartial\n\nstderr:\n",
            ),
            ToolResultSensitivity::Workspace,
        );
        assert_eq!(
            preview(&tool),
            [
                "stdout: output incomplete (capture ended: drain_deadline)",
                "stdout: partial",
            ]
        );
    }

    #[test]
    fn directory_list_preview_counts_json_entries_and_uses_result_truncation() {
        let effect_id = EffectId::new("directory-list-preview-effect").unwrap();
        let mut tool = ToolView {
            turn_id: TurnId::new("directory-list-preview-turn").unwrap(),
            attempt_id: ModelAttemptId::new("directory-list-preview-attempt").unwrap(),
            tool_call_id: ToolCallId::new("directory-list-preview-call").unwrap(),
            intent_digest: "sha256:directory-list-preview".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::WORKSPACE_LIST_OPERATION.to_owned(),
            arguments: serde_json::json!({"path": "dir\n\"truncated\":false"}).to_string(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: None,
                },
            )),
        };
        let set_result = |tool: &mut ToolView, value: serde_json::Value, sensitivity| {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.result = Some(
                ToolResult::json(
                    value.to_string(),
                    sensitivity,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        };

        for operation in [
            crate::WORKSPACE_LIST_OPERATION,
            crate::tools::REFERENCE_LIST_OPERATION,
        ] {
            tool.operation = operation.to_owned();
            set_result(
                &mut tool,
                serde_json::json!({
                    "path": "目录\n\"entries\":[],\"truncated\":false",
                    "entries": [
                        {"name": "one\n\"truncated\":false", "path": "目录/one"},
                        {"name": "二\\\"entries\":[]", "path": "目录/二"}
                    ],
                    "truncated": true,
                    "next_cursor": "opaque"
                }),
                ToolResultSensitivity::Workspace,
            );
            assert_eq!(
                preview(&tool),
                ["Listed 2 entries · more entries available"]
            );

            set_result(
                &mut tool,
                serde_json::json!({
                    "path": "目录\ntruncated:true",
                    "entries": [{"name": "末\ntruncated:true"}],
                    "truncated": false
                }),
                ToolResultSensitivity::Workspace,
            );
            assert_eq!(preview(&tool), ["Listed 1 entry · no more entries"]);

            set_result(
                &mut tool,
                serde_json::json!({"entries": [], "truncated": false}),
                ToolResultSensitivity::Workspace,
            );
            assert_eq!(preview(&tool), ["Listed 0 entries · no more entries"]);
        }

        set_result(
            &mut tool,
            serde_json::json!({"entries": [{"name": "secret"}], "truncated": true}),
            ToolResultSensitivity::Sensitive,
        );
        assert!(preview(&tool).is_empty());

        let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
            unreachable!();
        };
        effect.outcome = EffectOutcome::Failed;
        effect.result = Some(
            ToolResult::json(
                r#"{"error":"version_changed"}"#,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap(),
        );
        assert_eq!(preview(&tool), ["version_changed"]);
    }

    #[test]
    fn search_preview_surfaces_only_header_omissions_and_distinguishes_partial_states() {
        let effect_id = EffectId::new("workspace-search-preview-effect").unwrap();
        let mut tool = ToolView {
            turn_id: TurnId::new("workspace-search-preview-turn").unwrap(),
            attempt_id: ModelAttemptId::new("workspace-search-preview-attempt").unwrap(),
            tool_call_id: ToolCallId::new("workspace-search-preview-call").unwrap(),
            intent_digest: "sha256:workspace-search-preview".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::WORKSPACE_SEARCH_OPERATION.to_owned(),
            arguments: r#"{"schema_version":1,"workspace_id":"primary","pattern":"needle"}"#
                .to_owned(),
            resources: vec!["workspace:workspace-search-preview:.:search".to_owned()],
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id: effect_id.clone(),
                    outcome: EffectOutcome::Applied,
                    result: Some(
                        ToolResult::text(
                            concat!(
                                "workspace_id: primary\n",
                                "operation: workspace.search\n",
                                "operation_access: read_only\n",
                                "scan_complete: false\n",
                                "overlong_lines_skipped: 6\n",
                                "overlong_line_files_affected: 2\n",
                                "maximum_line_bytes: 65536\n",
                                "omitted_lines_unlisted: 3\n",
                                "omitted_line: src/minified.js:2\n",
                                "omitted_line: \"src/line\\nname.js\":9\n",
                                "omitted_line: lib/hidden.rs:3\n",
                                "binary_files_detected: 0\n",
                                "output_truncated: false\n",
                                "output_omitted_bytes: 0\n\n",
                                "results:\n",
                                "scan_complete: true\n",
                                "overlong_lines_skipped: 0\n",
                                "omitted_line: forged-from-result-body:7\n",
                                "output_truncated: true\n",
                            ),
                            ToolResultSensitivity::Workspace,
                            ToolResultInjectionBoundary::ToolOutput,
                        )
                        .unwrap(),
                    ),
                },
            )),
        };

        let first = concat!(
            "workspace_id: primary\nscan_complete: true\noutput_truncated: false\n",
            "first_long_match: {\"path\":\"row-17.json\",\"line\":1,\"match_byte\":32762}\n",
            "\nresults:\nrow-17.json:1\n",
        );
        assert_eq!(
            super::search_preview(&tool, EffectOutcome::Applied, first).unwrap(),
            ["Match in workspace \"primary\" · \"row-17.json\":1 · byte 32762"]
        );
        let omissions = concat!(
            "workspace_id: primary\nscan_complete: false\nresults_kind: omitted_lines\n",
            "overlong_lines_skipped: 20\noverlong_line_files_affected: 20\n",
            "maximum_line_bytes: 65536\nomitted_lines_unlisted: 12\nomitted_line: row-01.json:1\n",
            "search_version: fixture\nbyte_offset: 266\nreturned_bytes: 14\n",
            "size_bytes: 280\neof: true\n\nresults:\nrow-20.json:1\n",
        );
        let page = super::search_preview(&tool, EffectOutcome::Applied, omissions).unwrap();
        assert!(!page.iter().any(|line| line.contains("row-01.json")));
        assert_eq!(
            page.last().unwrap(),
            "Omitted lines · bytes 266..280 of 280 · EOF"
        );

        let partial = preview(&tool);
        assert_eq!(
            partial,
            [
                "Search incomplete · some eligible content was not scanned",
                "Skipped 6 line(s) over 65536 bytes in 2 file(s); scanning continued after skipped lines",
                "omitted_line: src/minified.js:2",
                "omitted_line: \"src/line\\nname.js\":9",
                "Omitted line locations not shown: 4",
            ]
        );
        assert!(
            !partial
                .iter()
                .any(|line| line.contains("forged-from-result-body") || line.contains("hidden.rs"))
        );

        {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.result = Some(
                ToolResult::text(
                    concat!(
                        "workspace_id: primary\n",
                        "operation: workspace.search\n",
                        "operation_access: read_only\n",
                        "scan_complete: true\n",
                        "binary_files_detected: 0\n",
                        "output_truncated: true\n",
                        "output_omitted_bytes: 12\n\n",
                        "results:\nneedle\n",
                    ),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        }
        let truncated = preview(&tool);
        assert_eq!(
            truncated,
            ["Search result output was truncated · 12 bytes omitted from model output"]
        );

        if let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() {
            effect.result = Some(
                ToolResult::text(
                    concat!(
                        "workspace_id: primary\noperation: workspace.search\n",
                        "scan_complete: true\noutput_truncated: true\n",
                        "search_version: fixture\nbyte_offset: 12\nreturned_bytes: 4\n",
                        "size_bytes: 16\neof: true\n\nresults:\ntail",
                    ),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        }
        assert_eq!(preview(&tool), ["Search result bytes 12..16 of 16 · EOF"]);

        {
            let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() else {
                unreachable!();
            };
            effect.outcome = EffectOutcome::Cancelled;
            effect.result = Some(
                ToolResult::text(
                    concat!(
                        "workspace_id: primary\n",
                        "operation: workspace.search\n",
                        "operation_access: read_only\n",
                        "scan_complete: false\n",
                        "overlong_lines_skipped: 1\n",
                        "overlong_line_files_affected: 1\n",
                        "maximum_line_bytes: 65536\n",
                        "omitted_lines_unlisted: 0\n",
                        "omitted_line: src/minified.js:2\n",
                        "binary_files_detected: 0\n",
                        "output_truncated: true\n",
                        "output_omitted_bytes: 15\n\n",
                        "results:\n",
                    ),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        }
        tool.state = ToolViewState::Cancelled;
        let cancelled = preview(&tool);
        assert!(cancelled[0].contains("Search cancelled"), "{cancelled:?}");
        assert!(
            !cancelled
                .iter()
                .any(|line| line.contains("Search incomplete"))
        );
        assert!(
            cancelled
                .iter()
                .any(|line| line.contains("Skipped 1 line(s)"))
        );
        assert!(
            !cancelled
                .iter()
                .any(|line| line.contains("scanning continued"))
        );
        assert!(
            cancelled
                .iter()
                .any(|line| line == "omitted_line: src/minified.js:2")
        );
        assert!(
            !cancelled
                .iter()
                .any(|line| line.contains("locations not shown"))
        );
        assert!(
            cancelled
                .iter()
                .any(|line| line.contains("result output was truncated"))
        );
        assert!(
            cancelled
                .iter()
                .any(|line| line.contains("15 bytes omitted"))
        );
        assert!(
            !cancelled
                .iter()
                .any(|line| line.contains("Search completed"))
        );

        let mut unrelated = tool;
        unrelated.operation = "workspace.read".to_owned();
        if let Some(CanonicalToolOutcome::Effect(effect)) = unrelated.outcome.as_mut() {
            effect.outcome = EffectOutcome::Applied;
            effect.result = Some(
                ToolResult::text(
                    "private success",
                    ToolResultSensitivity::Sensitive,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        }
        unrelated.state = ToolViewState::Succeeded;
        assert!(preview(&unrelated).is_empty());
    }

    #[test]
    fn reference_search_preview_uses_header_after_newlines_in_path() {
        let reference_path = "src\n\nscan_complete: true";
        let skipped_path = format!(
            "{:?}",
            std::path::Path::new(reference_path).join("minified.js")
        );
        let effect_id = EffectId::new("reference-search-preview-effect").unwrap();
        let result = format!(
            concat!(
                "reference: shared\npath: {reference_path}\n",
                "operation: reference.search\n",
                "operation_access: read_only\n",
                "scan_complete: false\n",
                "overlong_lines_skipped: 1\n",
                "overlong_line_files_affected: 1\n",
                "maximum_line_bytes: 65536\n",
                "omitted_lines_unlisted: 0\n",
                "omitted_line: {skipped_path}:4\n",
                "binary_files_detected: 0\n",
                "output_truncated: false\n",
                "output_omitted_bytes: 0\n\n",
                "results:\n",
                "{skipped_path}:1:needle before\n",
                "{skipped_path}:5:needle after\n",
            ),
            reference_path = reference_path,
            skipped_path = skipped_path,
        );
        let mut tool = ToolView {
            turn_id: TurnId::new("reference-search-preview-turn").unwrap(),
            attempt_id: ModelAttemptId::new("reference-search-preview-attempt").unwrap(),
            tool_call_id: ToolCallId::new("reference-search-preview-call").unwrap(),
            intent_digest: "sha256:reference-search-preview".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: crate::tools::REFERENCE_SEARCH_OPERATION.to_owned(),
            arguments: serde_json::json!({
                "schema_version": 1,
                "reference": "shared",
                "path": reference_path,
                "pattern": "needle",
                "include": null
            })
            .to_string(),
            resources: vec![format!(
                "reference:shared:sha256:{}:{reference_path}:search",
                "0".repeat(64)
            )],
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: Some(
                        ToolResult::text(
                            result,
                            ToolResultSensitivity::Workspace,
                            ToolResultInjectionBoundary::ToolOutput,
                        )
                        .unwrap(),
                    ),
                },
            )),
        };

        assert!(super::is_workspace_search(&tool));
        assert_eq!(
            tool_subject(&tool),
            format!("needle in shared:{reference_path}")
        );
        assert_eq!(
            preview(&tool),
            vec![
                "Search incomplete · some eligible content was not scanned".to_owned(),
                "Skipped 1 line(s) over 65536 bytes in 1 file(s); scanning continued after skipped lines".to_owned(),
                format!("omitted_line: {skipped_path}:4"),
            ]
        );

        tool.principal_id = "different-builtin".to_owned();
        assert!(!super::is_workspace_search(&tool));
        assert!(preview(&tool).is_empty());
        assert_eq!(operation_label(&tool), "Tool");
        assert_eq!(tool_subject(&tool), reference_path);
        tool.principal_kind = ToolPrincipalKindView::Mcp;
        for principal_id in [BUILTIN_TOOL_PRINCIPAL_ID_V1, "external-server"] {
            tool.principal_id = principal_id.to_owned();
            assert!(!super::is_workspace_search(&tool));
            assert!(preview(&tool).is_empty());
            assert_eq!(operation_label(&tool), "Tool");
            assert_eq!(tool_subject(&tool), reference_path);
        }
    }
}
