use crate::changes::{ChangeFile, ChangeListing, ChangeScope, list_workspace_changes};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{
    ReviewBranchTarget, ReviewComparisonMode, SessionId, ToolResult, WorkspaceId,
};
use std::collections::{BTreeMap, HashMap};
use std::io;

mod branch_status;
pub(crate) mod coverage;
pub(crate) use coverage::manifest;
pub(crate) mod coverage_display;
pub(crate) mod findings;

pub(crate) use branch_status::{BranchReviewStatus, branch_review_status};

pub(crate) const MAX_REVIEW_TASK_BYTES: usize = 8 * 1024;
const REVIEW_FINDINGS: &str = "Report actionable defects supported by the selected changes and project contracts, with severity, Workspace ID and relative file path, line references and supporting evidence. Keep coverage notes separate from findings. Describe what you actually inspected and what remains unreviewed.";
const MUTABLE_REVIEW_FINDINGS: &str = "Report only actionable defects. Start each finding at the left margin: [F1] [P1] workspace path:line trigger and impact; then [F2], etc. Use P0-P3, Workspace ID, relative file path, line references and evidence. Number consecutively from F1, without bullets or headings. Separate unnumbered Excluded, Suggestions and Coverage (read and missed).";
const RECHECK_FINDINGS: &str = "Read relevant contracts or callers. For numbered originals, reuse each ID once, in any order, on its own line at column 1: [F1 resolved] evidence; [F2 still present] evidence; [F3 unverified] reason. Cite current Workspace ID, path, line/diff. Absence or an empty diff does not prove a fix; use unverified if evidence is insufficient. Report new defects on original paths separately without F IDs and explain incomplete material. For unnumbered originals, use their descriptions.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedReviewCommand {
    pub(crate) workspace_id: Option<WorkspaceId>,
    pub(crate) scope: ReviewScope,
    pub(crate) path: Option<String>,
    pub(crate) focus: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReviewScope {
    Single(ChangeScope),
    Uncommitted,
}

impl From<ChangeScope> for ReviewScope {
    fn from(scope: ChangeScope) -> Self {
        Self::Single(scope)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReviewSelection {
    New(ParsedReviewCommand),
    Continue {
        child_session_id: SessionId,
        focus: String,
    },
    Recheck {
        child_session_id: SessionId,
        focus: Option<String>,
    },
    Status {
        child_session_id: SessionId,
    },
}

pub(crate) fn parse_review_selection(input: &str) -> Result<ReviewSelection, String> {
    let rest = input
        .strip_prefix("/review")
        .expect("parse_review_selection is called for /review input")
        .trim();
    let (first, remaining) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if !matches!(first, "--continue" | "--recheck" | "--status") {
        return parse_review_command(input).map(ReviewSelection::New);
    }

    let (child, remaining) = option_value(
        remaining.trim_start(),
        first,
        "one research child Session ID",
    )?;
    let child_session_id = crate::research::canonical_research_child_session_id(&child)
        .map_err(|error| error.detail().to_owned())?;
    let focus = remaining.trim();
    if first == "--status" {
        return if focus.is_empty() {
            Ok(ReviewSelection::Status { child_session_id })
        } else {
            Err("/review --status accepts only one research child Session ID".to_owned())
        };
    }
    if first == "--continue" && focus.is_empty() {
        return Err("/review --continue requires a nonempty focus".to_owned());
    }
    if focus.starts_with('-') {
        return Err(format!(
            "/review {first} does not accept other options; provide a focus after the child ID"
        ));
    }
    if focus.len() > MAX_REVIEW_TASK_BYTES {
        return Err(format!(
            "/review {first} focus must be at most {MAX_REVIEW_TASK_BYTES} UTF-8 bytes"
        ));
    }
    if first == "--continue" {
        Ok(ReviewSelection::Continue {
            child_session_id,
            focus: focus.to_owned(),
        })
    } else {
        Ok(ReviewSelection::Recheck {
            child_session_id,
            focus: (!focus.is_empty()).then(|| focus.to_owned()),
        })
    }
}

pub(crate) fn parse_review_command(input: &str) -> Result<ParsedReviewCommand, String> {
    let rest = input
        .strip_prefix("/review")
        .expect("parse_review_command is called for /review input")
        .trim();
    let mut workspace_id = None;
    let mut standalone_scope = None;
    let mut branch_head = None;
    let mut base = None;
    let mut path = None;
    let mut focus = None;
    let mut arguments = rest;
    while !arguments.is_empty() {
        let (argument, remaining) = arguments
            .split_once(char::is_whitespace)
            .unwrap_or((arguments, ""));
        let remaining = remaining.trim_start();
        match argument {
            "--workspace" => {
                if workspace_id.is_some() {
                    return Err("/review --workspace may only be specified once".to_owned());
                }
                let (value, remaining) =
                    option_value(remaining, "--workspace", "one Workspace ID")?;
                workspace_id = Some(WorkspaceId::new(value).map_err(|error| error.to_string())?);
                arguments = remaining.trim_start();
            }
            "--staged" | "--uncommitted" | "--commit" => {
                if standalone_scope.is_some() || branch_head.is_some() || base.is_some() {
                    return Err("/review accepts only one change scope".to_owned());
                }
                if argument == "--staged" || argument == "--uncommitted" {
                    standalone_scope = Some(if argument == "--staged" {
                        ChangeScope::Staged.into()
                    } else {
                        ReviewScope::Uncommitted
                    });
                    arguments = remaining;
                } else {
                    let (revision, remaining) = option_value(remaining, argument, "one ref")?;
                    arguments = remaining.trim_start();
                    standalone_scope = Some(ChangeScope::Commit(revision).into());
                }
            }
            "--branch" => {
                if standalone_scope.is_some() || branch_head.is_some() {
                    return Err("/review accepts only one change scope and one --branch".to_owned());
                }
                let (revision, remaining) = option_value(remaining, argument, "one ref")?;
                branch_head = Some(revision);
                arguments = remaining.trim_start();
            }
            "--base" | "--merge-base" => {
                if standalone_scope.is_some() || base.is_some() {
                    return Err(
                        "/review accepts only one change scope and one of --base or --merge-base"
                            .to_owned(),
                    );
                }
                let (revision, remaining) = option_value(remaining, argument, "one ref")?;
                let comparison = if argument == "--base" {
                    ReviewComparisonMode::Exact
                } else {
                    ReviewComparisonMode::MergeBase
                };
                base = Some((revision, comparison));
                arguments = remaining.trim_start();
            }
            "--path" => {
                if path.is_some() {
                    return Err("/review --path may only be specified once".to_owned());
                }
                let (value, remaining) =
                    option_value(remaining, "--path", "one Workspace-relative path")?;
                path = Some(value);
                arguments = remaining.trim_start();
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown /review option {option}"));
            }
            _ => {
                focus = Some(arguments.to_owned());
                break;
            }
        }
    }
    let scope = match (standalone_scope, branch_head, base) {
        (Some(scope), None, None) => scope,
        (None, Some(head), Some((base, comparison))) => ChangeScope::Branch {
            head,
            base,
            comparison,
        }
        .into(),
        (None, Some(_), None) => {
            return Err("/review --branch requires --base or --merge-base".to_owned());
        }
        (None, None, Some((base, ReviewComparisonMode::Exact))) => ChangeScope::Base(base).into(),
        (None, None, Some((_, ReviewComparisonMode::MergeBase))) => {
            return Err("/review --merge-base requires --branch".to_owned());
        }
        (None, None, None) => ChangeScope::Worktree.into(),
        _ => unreachable!("scope options are checked as they are parsed"),
    };
    Ok(ParsedReviewCommand {
        workspace_id,
        scope,
        path,
        focus,
    })
}

fn option_value<'a>(
    arguments: &'a str,
    option: &str,
    description: &str,
) -> Result<(String, &'a str), String> {
    let end = option_value_end(arguments);
    let raw = &arguments[..end];
    if raw.is_empty()
        || matches!(
            raw,
            "--staged"
                | "--uncommitted"
                | "--base"
                | "--merge-base"
                | "--branch"
                | "--commit"
                | "--path"
                | "--workspace"
        )
    {
        return Err(format!("/review {option} requires {description}"));
    }

    // An empty quoted prefix keeps an initial # literal instead of a shlex comment.
    let words = shlex::split(&format!("''{raw}"))
        .ok_or_else(|| format!("/review {option} has an unclosed quote or trailing escape"))?;
    let value = words.into_iter().next().expect("a quoted word is present");
    if value.is_empty() {
        return Err(format!("/review {option} requires {description}"));
    }
    Ok((value, &arguments[end..]))
}

fn option_value_end(arguments: &str) -> usize {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in arguments.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            (None, character) if character.is_whitespace() => return index,
            _ => {}
        }
    }
    arguments.len()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedReview {
    pub(crate) workspace_id: WorkspaceId,
    pub(crate) target: String,
    pub(crate) scope: String,
    pub(crate) resolved_base: Option<String>,
    pub(crate) resolved_head: Option<String>,
    pub(crate) branch: Option<ReviewBranchTarget>,
    pub(crate) selected_paths: Vec<String>,
    pub(crate) untracked_paths: Vec<String>,
    pub(crate) task: String,
}

pub(crate) enum ReviewListings {
    Single(ChangeListing),
    Uncommitted {
        staged: ChangeListing,
        worktree: ChangeListing,
    },
}

pub(crate) fn list_review_changes(
    workspace: &ManagedWorkspace,
    scope: &ReviewScope,
    cancellation: &ProcessCancellation,
) -> io::Result<ReviewListings> {
    match scope {
        ReviewScope::Single(scope) => Ok(ReviewListings::Single(list_workspace_changes(
            workspace,
            scope,
            cancellation,
        )?)),
        ReviewScope::Uncommitted => Ok(ReviewListings::Uncommitted {
            staged: list_workspace_changes(workspace, &ChangeScope::Staged, cancellation)?,
            worktree: list_workspace_changes(workspace, &ChangeScope::Worktree, cancellation)?,
        }),
    }
}

impl ReviewListings {
    pub(crate) fn prepare(
        &self,
        path: Option<&str>,
        focus: Option<&str>,
    ) -> io::Result<PreparedReview> {
        match self {
            Self::Single(listing) => prepare_review(listing, path, focus),
            Self::Uncommitted { staged, worktree } => {
                prepare_uncommitted_review(staged, worktree, path, focus)
            }
        }
    }

    pub(crate) fn prepare_recheck(
        &self,
        original: &codepursuit_protocol::ReviewStartedPayload,
        focus: Option<&str>,
    ) -> io::Result<String> {
        match self {
            Self::Single(listing) => prepare_review_recheck(listing, original, focus),
            Self::Uncommitted { staged, worktree } => {
                prepare_uncommitted_recheck(staged, worktree, original, focus)
            }
        }
    }
}

pub(crate) fn prepare_review(
    listing: &ChangeListing,
    path: Option<&str>,
    focus: Option<&str>,
) -> io::Result<PreparedReview> {
    let (selected_files, path) = select_files(listing.files.iter(), path)?;
    let selected_paths = selected_files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    let untracked_paths = selected_files
        .iter()
        .filter(|file| file.status == "??" || file.status.ends_with("+??"))
        .map(|file| file.path.clone())
        .collect();
    let target = target_label(listing);
    let scope = scope_label(listing);
    let resolved_base = listing.base_commit.clone();
    let resolved_head = listing.head_commit.clone();
    let branch = match &listing.scope {
        ChangeScope::Branch {
            head,
            base,
            comparison,
        } => Some(ReviewBranchTarget {
            base_ref: base.clone(),
            head_ref: head.clone(),
            comparison: *comparison,
            base_ref_commit: listing
                .base_ref_commit
                .clone()
                .expect("branch listing resolves its base ref"),
        }),
        _ => None,
    };
    let task = review_task(listing, &target, &selected_files, path, focus)?;
    Ok(PreparedReview {
        workspace_id: listing.workspace_id.clone(),
        target,
        scope,
        resolved_base,
        resolved_head,
        branch,
        selected_paths,
        untracked_paths,
        task,
    })
}

fn select_files<'a, 'b>(
    files: impl Iterator<Item = &'a ChangeFile>,
    requested: Option<&'b str>,
) -> io::Result<(Vec<&'a ChangeFile>, Option<&'b str>)> {
    let requested = normalize_review_path(requested)?;
    let selected = files
        .filter(|file| review_path_selected(&file.path, requested))
        .collect::<Vec<_>>();
    ensure_review_path_selected(requested, selected.is_empty())?;
    Ok((selected, requested))
}

fn normalize_review_path(requested: Option<&str>) -> io::Result<Option<&str>> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if requested.starts_with('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "review path must be Workspace-relative, not absolute",
        ));
    }
    let requested = requested.trim_end_matches('/');
    if requested.is_empty() || requested == "." {
        return Ok(None);
    }
    codepursuit_core::WorkspaceRelativePathV1::new(requested.to_owned()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("review path is not a Workspace-relative file or directory: {error}"),
        )
    })?;
    Ok(Some(requested))
}

fn review_path_selected(path: &str, requested: Option<&str>) -> bool {
    requested.is_none_or(|requested| {
        path == requested
            || path
                .strip_prefix(requested)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn ensure_review_path_selected(requested: Option<&str>, empty: bool) -> io::Result<()> {
    if let Some(requested) = requested.filter(|_| empty) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("path is not present in the selected change scope: {requested}"),
        ));
    }
    Ok(())
}

pub(crate) fn target_label(listing: &ChangeListing) -> String {
    match &listing.scope {
        ChangeScope::Worktree => "worktree (unstaged + untracked)".to_owned(),
        ChangeScope::Staged => "staged".to_owned(),
        ChangeScope::Base(_) => format!(
            "base {} (tracked worktree + untracked)",
            listing
                .base_commit
                .as_deref()
                .expect("base listing resolves its commit")
        ),
        ChangeScope::Commit(_) => {
            let head = listing
                .head_commit
                .as_deref()
                .expect("commit listing resolves its head");
            match listing.base_commit.as_deref() {
                Some(base) => format!("commit {head} (first parent {base})"),
                None => format!("commit {head} (root; empty tree)"),
            }
        }
        ChangeScope::Branch {
            head,
            base,
            comparison,
        } => {
            let head_commit = listing
                .head_commit
                .as_deref()
                .expect("branch listing resolves its head");
            let base_ref_commit = listing
                .base_ref_commit
                .as_deref()
                .expect("branch listing resolves its base ref");
            match comparison {
                ReviewComparisonMode::Exact => format!(
                    "branch exact: base {base} ({base_ref_commit}) -> head {head} ({head_commit})"
                ),
                ReviewComparisonMode::MergeBase => {
                    let baseline = listing
                        .base_commit
                        .as_deref()
                        .expect("branch listing resolves its baseline");
                    format!(
                        "branch merge-base: base {base} ({base_ref_commit}); baseline {baseline} -> head {head} ({head_commit})"
                    )
                }
            }
        }
    }
}

pub(crate) fn outcome_metrics(result: Option<&ToolResult>) -> (String, String) {
    let Some(result) = result else {
        return ("unknown".to_owned(), "unavailable".to_owned());
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(result.content().as_str()) else {
        return ("unknown".to_owned(), "unavailable".to_owned());
    };
    let request_count = value
        .get("model_requests")
        .and_then(serde_json::Value::as_u64);
    let requests =
        request_count.map_or_else(|| "unknown".to_owned(), |requests| requests.to_string());
    let usage = review_usage_summary(value.get("usage"), request_count);
    (requests, usage)
}

pub(crate) fn review_usage_summary(
    usage: Option<&serde_json::Value>,
    request_count: Option<u64>,
) -> String {
    let Some(usage) = usage.and_then(serde_json::Value::as_array) else {
        return "unavailable".to_owned();
    };
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for entry in usage.iter().filter(|entry| !entry.is_null()) {
        let source = entry.get("source").and_then(serde_json::Value::as_str);
        let finality = entry.get("finality").and_then(serde_json::Value::as_str);
        let is_estimate = source == Some("local_estimate");
        groups
            .entry((is_estimate, source, finality))
            .or_default()
            .push(entry);
    }
    if groups.is_empty() {
        return "unavailable".to_owned();
    }
    let observed = groups.values().map(Vec::len).sum::<usize>();
    let request_count =
        request_count.map_or_else(|| "unknown".to_owned(), |count| count.to_string());
    let coverage = format!("observations={observed}/{request_count}");
    let single_group = groups.len() == 1;
    let mut subtotals = Vec::new();
    for ((_, source, finality), observations) in groups {
        let count = observations.len();
        let mut counters = Vec::new();
        for (key, label) in [
            ("input_tokens", "input"),
            ("output_tokens", "output"),
            ("cache_creation_input_tokens", "cache creation"),
            ("cached_input_tokens", "cache read"),
            ("reasoning_tokens", "reasoning"),
            ("total_tokens", "total"),
        ] {
            let mut total = 0_u64;
            let mut reported = 0_usize;
            for observation in &observations {
                if let Some(value) = observation.get(key).and_then(serde_json::Value::as_u64) {
                    let Some(next) = total.checked_add(value) else {
                        return "unavailable (usage counter overflow)".to_owned();
                    };
                    total = next;
                    reported += 1;
                }
            }
            if reported == count {
                counters.push(format!("{label} {total}"));
            } else if reported > 0 {
                counters.push(format!(
                    "{label} {total} ({reported}/{count} reported observations)"
                ));
            }
        }
        let facts = if counters.is_empty() {
            "reported without token counts".to_owned()
        } else {
            counters.join(", ")
        };
        let (state, status) = match finality {
            Some("final") => ("final", "final"),
            Some("provisional") => ("provisional", "provisional"),
            _ => ("mixed", "unknown-finality"),
        };
        if single_group {
            let source = source.unwrap_or("mixed-source");
            return format!("{source}/{state} · {coverage} ({count} {status}) · {facts}");
        }
        let label = match source {
            Some("provider_reported") => "Provider",
            Some("local_estimate") => "Local estimate",
            _ => "Unknown source",
        };
        subtotals.push(format!("{label} ({count} {status}) · {facts}"));
    }
    format!("{coverage} · {}", subtotals.join(" | "))
}

pub(crate) fn review_summary(result: Option<&ToolResult>) -> String {
    let Some(result) = result else {
        return "unavailable".to_owned();
    };
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(result.content().as_str())
        && let Some(summary) = value.get("summary").and_then(serde_json::Value::as_str)
    {
        return match finding_recheck_note_from_value(&value) {
            Some(note) => format!("{note}\n\n{summary}"),
            None => summary.to_owned(),
        };
    }
    let content = result.content().as_str();
    if content.is_empty() {
        "unavailable".to_owned()
    } else {
        content.to_owned()
    }
}

pub(crate) fn finding_recheck_note(result: &ToolResult) -> Option<String> {
    let value = serde_json::from_str(result.content().as_str()).ok()?;
    finding_recheck_note_from_value(&value)
}

fn finding_recheck_note_from_value(value: &serde_json::Value) -> Option<String> {
    value.get("summary")?.as_str()?;
    let recheck = value.get("finding_recheck")?;
    let original_index = recheck.get("original_ledger_index")?.as_u64()?;
    let prefix = format!("Original review: ledger {original_index}");
    if recheck
        .get("truncated")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Some(format!(
            "{prefix}\n\nRecheck summary truncated; inspect the full child session to check the original findings."
        ));
    }

    // An 8 KiB original summary cannot contain more top-level IDs than this:
    // even a bare `[F1]` needs four bytes plus a newline, except on the last line.
    const MAX_ORIGINAL_FINDINGS: u64 = (8 * 1024 + 1) / 5;
    let count = recheck.get("original_count")?.as_u64()?;
    if count > MAX_ORIGINAL_FINDINGS {
        return None;
    }
    let reported = recheck.get("reported")?.as_object()?;
    if reported.values().any(|status| {
        !matches!(
            status.as_str(),
            Some("resolved" | "still present" | "unverified" | "ambiguous")
        )
    }) {
        return None;
    }
    let mut missing = Vec::new();
    let mut ambiguous = Vec::new();
    let numbers: Vec<u64> = match recheck.get("original_ids") {
        Some(ids) => serde_json::from_value(ids.clone()).ok()?,
        None => (1..=count).collect(),
    };
    for number in numbers {
        let id = format!("F{number}");
        match reported.get(&id) {
            None => missing.push(id),
            Some(status) if status.as_str() == Some("ambiguous") => ambiguous.push(id),
            Some(_) => {}
        }
    }
    if missing.is_empty() && ambiguous.is_empty() {
        return None;
    }
    let mut note = prefix;
    if !missing.is_empty() {
        note.push_str(&format!(
            "\n\nNot reported this round: {}",
            missing.join(", ")
        ));
    }
    if !ambiguous.is_empty() {
        note.push_str(&format!(
            "\n\nAmbiguous this round: {}",
            ambiguous.join(", ")
        ));
    }
    Some(note)
}

fn scope_label(listing: &ChangeListing) -> String {
    match &listing.scope {
        ChangeScope::Worktree => "worktree".to_owned(),
        ChangeScope::Staged => "staged".to_owned(),
        ChangeScope::Base(_) => "base".to_owned(),
        ChangeScope::Commit(_) => "commit".to_owned(),
        ChangeScope::Branch { .. } => "branch".to_owned(),
    }
}

fn review_task(
    listing: &ChangeListing,
    target: &str,
    selected_files: &[&ChangeFile],
    path: Option<&str>,
    focus: Option<&str>,
) -> io::Result<String> {
    let focus = focus
        .map(str::trim)
        .filter(|focus| !focus.is_empty())
        .unwrap_or("Review the selected changes for correctness, regressions, security, and missing tests.");
    let task = match &listing.scope {
        ChangeScope::Worktree => {
            current_review_task(listing, target, selected_files, path, focus, false, None)?
        }
        ChangeScope::Staged => {
            current_review_task(listing, target, selected_files, path, focus, true, None)?
        }
        ChangeScope::Base(_) => current_review_task(
            listing,
            target,
            selected_files,
            path,
            focus,
            false,
            Some(
                listing
                    .base_commit
                    .as_deref()
                    .expect("base listing resolves its commit"),
            ),
        )?,
        ChangeScope::Commit(_) | ChangeScope::Branch { .. } => {
            let files = serde_json::to_string(selected_files).map_err(io::Error::other)?;
            historical_review_task(listing, target, &files, path, focus)?
        }
    };
    validate_review_task(task)
}

fn validate_review_task(task: String) -> io::Result<String> {
    if task.len() > MAX_REVIEW_TASK_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "review task is {} bytes; the maximum is {} bytes",
                task.len(),
                MAX_REVIEW_TASK_BYTES
            ),
        ));
    }
    Ok(task)
}

fn current_review_diff_arguments(
    listing: &ChangeListing,
    staged: bool,
    base: Option<&str>,
) -> serde_json::Value {
    let mut diff_arguments =
        serde_json::json!({ "workspace_id": listing.workspace_id, "staged": staged });
    if let Some(base) = base {
        diff_arguments["base"] = serde_json::json!(base);
    }
    diff_arguments
}

fn current_review_material(staged: bool) -> &'static str {
    if staged {
        "The target is the index diff. Use git.diff for selected changes, including staged new files (status A). workspace.read provides live Workspace context, not index evidence. Cite index-diff lines."
    } else {
        "Use git.diff for selected tracked changes. For every selected file with status ?? or ending in +??, read the live untracked file with workspace.read; D+?? requires both the tracked deletion from git.diff and the untracked file. Page to EOF with line_start=next_line and same read_version; if final_line_truncated, use byte_offset=next_byte and same read_version, then each next_byte until EOF."
    }
}

pub(crate) fn prepare_review_recheck(
    listing: &ChangeListing,
    original: &codepursuit_protocol::ReviewStartedPayload,
    focus: Option<&str>,
) -> io::Result<String> {
    let files_by_path = listing
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect::<HashMap<_, _>>();
    let mut selected_files = Vec::new();
    let mut missing_paths = Vec::new();
    for path in &original.selected_paths {
        match files_by_path.get(path.as_str()) {
            Some(file) => selected_files.push((file.path.as_str(), file.status.as_str())),
            None => missing_paths.push(path),
        }
    }
    let (staged, base) = match &listing.scope {
        ChangeScope::Worktree => (false, None),
        ChangeScope::Staged => (true, None),
        ChangeScope::Base(_) => (
            false,
            Some(
                listing
                    .base_commit
                    .as_deref()
                    .expect("base listing resolves its commit"),
            ),
        ),
        ChangeScope::Commit(_) | ChangeScope::Branch { .. } => {
            unreachable!("recheck preflight uses a mutable scope")
        }
    };
    let workspace_id = serde_json::to_string(&listing.workspace_id).map_err(io::Error::other)?;
    let files = serde_json::to_string(&selected_files).map_err(io::Error::other)?;
    let missing = serde_json::to_string(&missing_paths).map_err(io::Error::other)?;
    let diff_arguments = current_review_diff_arguments(listing, staged, base);
    let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
    let focus = focus.unwrap_or("Prior findings.");
    let base = listing.base_commit.as_deref().unwrap_or("none");
    let target = format!("Recheck · {}", original.target);
    let material = if staged {
        "Inspect index diffs, including absent paths; cite index diff lines. workspace.read is live context, not index evidence."
    } else {
        "Inspect tracked diffs; use workspace.read for ??/+?? (D+?? needs both) and absent paths, even if now tracked."
    };
    let task = format!(
        "Recheck this session.\nWorkspace ID (JSON): {workspace_id}\nScope: {target}\nBase commit: {base}\nSelected files (JSON): {files}\nAbsent from preflight listing (JSON): {missing}\ngit.diff arguments: {diff_arguments}\nFocus: {focus}\nPairs and absent paths form the original selection. {material}\nPage git.diff one exact original path at a time to EOF with byte_offset=next_byte, same path and diff_version. Page workspace.read to EOF with line_start=next_line and same read_version; if final_line_truncated, use byte_offset=next_byte with that read_version to EOF. Index and Workspace are live.\n{RECHECK_FINDINGS}"
    );
    validate_review_task(task)
}

type UncommittedStatuses<'a> = (Option<&'a str>, Option<&'a str>);

fn uncommitted_files<'a>(
    staged: &'a ChangeListing,
    worktree: &'a ChangeListing,
    original_paths: Option<&'a [String]>,
) -> BTreeMap<&'a str, UncommittedStatuses<'a>> {
    let mut files = original_paths
        .into_iter()
        .flatten()
        .map(|path| (path.as_str(), (None, None)))
        .collect::<BTreeMap<_, _>>();
    for (listing, is_staged) in [(staged, true), (worktree, false)] {
        for file in &listing.files {
            let statuses = if original_paths.is_some() {
                files.get_mut(file.path.as_str())
            } else {
                Some(files.entry(file.path.as_str()).or_default())
            };
            if let Some(statuses) = statuses {
                if is_staged {
                    statuses.0 = Some(file.status.as_str());
                } else {
                    statuses.1 = Some(file.status.as_str());
                }
            }
        }
    }
    files
}

fn prepare_uncommitted_review(
    staged: &ChangeListing,
    worktree: &ChangeListing,
    path: Option<&str>,
    focus: Option<&str>,
) -> io::Result<PreparedReview> {
    let path = normalize_review_path(path)?;
    let mut files = uncommitted_files(staged, worktree, None);
    files.retain(|name, _| review_path_selected(name, path));
    ensure_review_path_selected(path, files.is_empty())?;
    let selected_paths = files.keys().map(|name| (*name).to_owned()).collect();
    let untracked_paths = files
        .iter()
        .filter(|(_, (_, status))| {
            status.is_some_and(|status| status == "??" || status.ends_with("+??"))
        })
        .map(|(path, _)| (*path).to_owned())
        .collect();
    let target = "uncommitted (staged + unstaged + untracked)".to_owned();
    let task = uncommitted_review_task(staged, &target, &files, path, focus, false)?;
    Ok(PreparedReview {
        workspace_id: staged.workspace_id.clone(),
        target,
        scope: "uncommitted".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths,
        untracked_paths,
        task,
    })
}

fn prepare_uncommitted_recheck(
    staged: &ChangeListing,
    worktree: &ChangeListing,
    original: &codepursuit_protocol::ReviewStartedPayload,
    focus: Option<&str>,
) -> io::Result<String> {
    let target = format!("Recheck · {}", original.target);
    if !manifest::uses_manifest(&original.task) {
        let files = uncommitted_files(staged, worktree, Some(&original.selected_paths));
        let task = uncommitted_review_task(staged, &target, &files, None, focus, true)?;
        if !manifest::uses_manifest(&task) {
            return Ok(task);
        }
    }
    manifest::task(
        &original.workspace_id,
        &target,
        &manifest::arguments(&original.task)?,
        focus.unwrap_or("Prior findings."),
        true,
    )
}

fn uncommitted_review_task(
    staged: &ChangeListing,
    target: &str,
    files: &BTreeMap<&str, UncommittedStatuses<'_>>,
    path: Option<&str>,
    focus: Option<&str>,
    recheck: bool,
) -> io::Result<String> {
    let workspace_id = serde_json::to_string(&staged.workspace_id).map_err(io::Error::other)?;
    let mut diff_arguments = serde_json::json!({"workspace_id": staged.workspace_id});
    if let Some(path) = path {
        diff_arguments["path"] = serde_json::json!(path);
    }
    let rows = files
        .iter()
        .map(|(path, (staged, worktree))| (*path, *staged, *worktree))
        .collect::<Vec<_>>();
    let mut rows = serde_json::to_value(&rows).map_err(io::Error::other)?;
    let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
    let focus = focus.unwrap_or(if recheck {
        "Prior findings."
    } else {
        "Review the selected changes for correctness, regressions, security, and missing tests."
    });
    let render = |rows: &serde_json::Value,
                  suffix_instruction: &str,
                  status_pairs: Option<&serde_json::Value>,
                  short_recheck: bool|
     -> io::Result<String> {
        let files = serde_json::to_string(rows).map_err(io::Error::other)?;
        if recheck && short_recheck {
            let (status_line, rows_instruction) = match status_pairs {
                Some(status_pairs) => (
                    format!("Status pairs (JSON): {status_pairs}\n"),
                    "Each row is [path, pair index]; indices start at 0 in Status pairs, where each pair is [staged status, worktree status].",
                ),
                None => (
                    String::new(),
                    "Each row is [path, staged status, worktree status].",
                ),
            };
            return Ok(format!(
                "Recheck this session.\nWorkspace ID (JSON): {workspace_id}\nScope: {target}\nSelected files (JSON): {files}\n{status_line}git.diff arguments: {diff_arguments}\nFocus: {focus}\n{rows_instruction} Null means absent from that plane. The rows are the complete original selection; do not include new siblings. For each original path, use git.diff with that exact path for each plane with a tracked change: staged=true compares HEAD to index; staged=false compares index to Workspace. Use workspace.read for ??/+?? and paths absent from both listings, even if now tracked; D+?? needs the deletion diff and file. workspace.read is live context, not index evidence. Page git.diff to EOF with byte_offset=next_byte and the same path, arguments and diff_version. Page workspace.read to EOF with line_start=next_line and the same read_version; if final_line_truncated use byte_offset=next_byte with that read_version until EOF. HEAD, index and Workspace are live; unborn HEAD uses the empty tree. Report incomplete material.\n{RECHECK_FINDINGS}"
            ));
        }
        let (opening, diff_instruction, ending) = if recheck {
            (
                "Recheck this session.",
                "For each original path, use git.diff with that exact path for each plane with a tracked change. Use workspace.read to inspect paths absent from both listings, even if now tracked; do not include new sibling paths.",
                RECHECK_FINDINGS,
            )
        } else {
            (
                "Review the selected changes.",
                "For each plane with tracked changes, use the common git.diff arguments and page its aggregate diff; narrow to selected literal paths as needed. Inspect only the selected paths if the live diff includes new paths.",
                MUTABLE_REVIEW_FINDINGS,
            )
        };
        Ok(format!(
            "{opening}\nWorkspace ID (JSON): {workspace_id}\nScope: {target}\nSelected files (JSON): {files}\ngit.diff arguments: {diff_arguments}\nFocus: {focus}\nEach row is [path, staged status, worktree status]; null means absent from that plane. {suffix_instruction}The rows are the complete selection. {diff_instruction} Add staged=true for HEAD-to-index changes and staged=false for index-to-worktree changes; inspect both planes separately when both contain changes. Page each git.diff to EOF with byte_offset=next_byte, the same arguments, path and diff_version. For worktree status ?? or ending in +??, read the untracked file with workspace.read; D+?? requires both the tracked deletion and untracked content. workspace.read is live context, not index evidence. Page workspace.read to EOF with line_start=next_line and the same read_version; if final_line_truncated, use byte_offset=next_byte with that read_version until EOF. Git compares staged changes against the current HEAD, or the empty tree if HEAD is unborn. HEAD, index and Workspace are live and may change. If selected material cannot be read to EOF, report what was incomplete and why.\n{ending}"
        ))
    };
    let task = render(&rows, "", None, false)?;
    let finish = |candidate: String| {
        if candidate.len() <= MAX_REVIEW_TASK_BYTES {
            return Ok(candidate);
        }
        let paths = files.keys().copied().collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&paths).map_err(io::Error::other)?.len();
        if bytes > codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "review paths alone need {bytes} bytes, beyond the 64 KiB manifest limit. Narrow --path. The inline task maximum is {MAX_REVIEW_TASK_BYTES} bytes."
                ),
            ));
        }
        manifest::task(
            &staged.workspace_id,
            target,
            &diff_arguments,
            focus,
            recheck,
        )
    };
    if recheck && task.len() > MAX_REVIEW_TASK_BYTES {
        let short = render(&rows, "", None, true)?;
        if short.len() <= MAX_REVIEW_TASK_BYTES {
            return Ok(short);
        }
        let mut pair_indices = BTreeMap::new();
        let mut status_pairs = Vec::new();
        let compact_rows = files
            .iter()
            .map(|(path, statuses)| {
                let index = *pair_indices.entry(*statuses).or_insert_with(|| {
                    let index = status_pairs.len();
                    status_pairs.push(*statuses);
                    index
                });
                (*path, index)
            })
            .collect::<Vec<_>>();
        let compact_rows = serde_json::to_value(compact_rows).map_err(io::Error::other)?;
        let status_pairs = serde_json::to_value(status_pairs).map_err(io::Error::other)?;
        let compact = render(&compact_rows, "", Some(&status_pairs), true)?;
        return finish(if compact.len() < short.len() {
            compact
        } else {
            short
        });
    }
    let Some(path) = path.filter(|_| task.len() > MAX_REVIEW_TASK_BYTES) else {
        return finish(task);
    };
    let first = files
        .keys()
        .next()
        .expect("a filtered selection is nonempty");
    rows[0][0] = serde_json::json!({
        "suffix": first.strip_prefix(path).expect("selected paths share the requested prefix"),
    });
    finish(render(
        &rows,
        "For a suffix path, prepend git.diff.path. ",
        None,
        false,
    )?)
}

fn current_review_task(
    listing: &ChangeListing,
    target: &str,
    selected_files: &[&ChangeFile],
    path: Option<&str>,
    focus: &str,
    staged: bool,
    base: Option<&str>,
) -> io::Result<String> {
    let mut diff_arguments = current_review_diff_arguments(listing, staged, base);
    if let Some(path) = path {
        diff_arguments["path"] = serde_json::json!(path);
    }
    let material = current_review_material(staged);
    let base = listing.base_commit.as_deref().unwrap_or("none");
    let workspace_id = serde_json::to_string(&listing.workspace_id).map_err(io::Error::other)?;
    let render = |files: &str, diff_instruction: &str| {
        format!(
            "Review the selected changes.\nWorkspace ID (JSON): {workspace_id}\nScope: {target}\nResolved base commit: {base}\nSelected files (JSON): {files}\ngit.diff arguments: {diff_arguments}\nFocus: {focus}\nFor workspace.read of selected files, use workspace_id={workspace_id}. {material}\n{diff_instruction} If any selected material cannot be read to EOF, report what was incomplete and why.\nThe selected file list and resolved base are fixed for this request; the index and Workspace remain live and may change. Read surrounding context when needed. {MUTABLE_REVIEW_FINDINGS}"
        )
    };
    let files = serde_json::to_string(selected_files).map_err(io::Error::other)?;
    let task = render(
        &files,
        "Use git.diff arguments above. Narrow to literal paths as needed. Page to EOF with byte_offset=next_byte, same arguments and diff_version.",
    );
    let Some(path) = path.filter(|_| task.len() > MAX_REVIEW_TASK_BYTES) else {
        return Ok(task);
    };

    let first = selected_files
        .first()
        .expect("a filtered selection contains at least one file");
    let mut compact_files = serde_json::to_value(selected_files).map_err(io::Error::other)?;
    compact_files[0] = serde_json::json!({
        "suffix": first
            .path
            .strip_prefix(path)
            .expect("selected paths share the requested prefix"),
        "status": first.status,
    });
    let compact_files = serde_json::to_string(&compact_files).map_err(io::Error::other)?;
    Ok(render(
        &compact_files,
        "Path = git.diff.path + suffix. Page git.diff to EOF with byte_offset=next_byte, same arguments and diff_version.",
    ))
}

fn historical_review_task(
    listing: &ChangeListing,
    target: &str,
    files: &str,
    path: Option<&str>,
    focus: &str,
) -> io::Result<String> {
    let head = listing
        .head_commit
        .as_deref()
        .expect("historical listing resolves its head");
    let workspace_id = serde_json::to_string(&listing.workspace_id).map_err(io::Error::other)?;
    let mut diff = serde_json::json!({
        "workspace_id": listing.workspace_id,
        "staged": false,
        "head": head,
    });
    if let Some(path) = path {
        diff["path"] = serde_json::json!(path);
    }
    let (scope, baseline_context, material_scope, comparison_context) = if let Some(base) =
        listing.base_commit.as_deref()
    {
        diff["base"] = serde_json::json!(base);
        diff["merge_base"] = serde_json::json!(false);
        match &listing.scope {
            ChangeScope::Branch { comparison, .. } => (
                target,
                " For deleted files and baseline context, set commit to the actual comparison baseline above (commit=git.diff.base).",
                "comparison",
                match comparison {
                    ReviewComparisonMode::Exact => {
                        "The exact git.diff arguments compare from the fixed baseline to the fixed target. "
                    }
                    ReviewComparisonMode::MergeBase => {
                        "The merge-base was resolved in preflight. The exact git.diff arguments compare from the fixed baseline to the fixed target; do not recompute the merge-base. "
                    }
                },
            ),
            _ => (
                "commit against its first parent",
                " For deleted files and parent context, set commit to the base value above (commit=git.diff.base).",
                "commit",
                "",
            ),
        }
    } else {
        diff["empty_tree"] = serde_json::json!(true);
        ("root commit against the empty tree", "", "commit", "")
    };
    Ok(format!(
        "Review the selected changes.\nWorkspace ID (JSON): {workspace_id}\nScope: {scope}\nSelected files (JSON): {files}\ngit.diff arguments: {diff}\nFocus: {focus}\n{comparison_context}Use git.diff with the arguments above to inspect the selected changes. When path is omitted, the diff covers the full {material_scope}. Continue using the same arguments and path with byte_offset=next_byte and the same diff_version until EOF. You may narrow path to an individual selected file when needed; use the same path for all pages of that narrower diff. To discover unknown paths for historical context, call git.glob with the same workspace_id and commit set to the head value above (commit=git.diff.head). Continue with offset=next_offset and the same workspace_id, commit, and pattern until eof. Call git.read_file with that same workspace_id and commit and a discovered or known literal path.{baseline_context} Read each file to EOF: continue with byte_offset=next_byte while keeping the same workspace_id, commit, and path. Do not use workspace.glob to discover historical paths. Do not use workspace.read, git.status, or live Workspace or index contents as evidence for the {material_scope} or its historical context. If binary or mode-only changes or other selected material cannot be fully inspected, identify the affected paths and unreviewed aspects. If any selected material cannot be read to EOF, report what was incomplete and why.\n{REVIEW_FINDINGS}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const COMMIT_PARENT: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const BRANCH_BASE: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn listing(scope: ChangeScope, paths: &[&str]) -> ChangeListing {
        let files = paths.iter().map(|path| (*path, "M")).collect::<Vec<_>>();
        listing_with_statuses(scope, &files)
    }

    fn listing_with_statuses(scope: ChangeScope, files: &[(&str, &str)]) -> ChangeListing {
        ChangeListing {
            workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
            base_commit: match &scope {
                ChangeScope::Base(commit) => Some(commit.clone()),
                ChangeScope::Commit(_) => Some(COMMIT_PARENT.to_owned()),
                ChangeScope::Branch { comparison, .. } => Some(match comparison {
                    ReviewComparisonMode::Exact => BRANCH_BASE.to_owned(),
                    ReviewComparisonMode::MergeBase => COMMIT_PARENT.to_owned(),
                }),
                ChangeScope::Worktree | ChangeScope::Staged => None,
            },
            head_commit: match &scope {
                ChangeScope::Commit(_) | ChangeScope::Branch { .. } => Some(COMMIT_HEAD.to_owned()),
                ChangeScope::Worktree | ChangeScope::Staged | ChangeScope::Base(_) => None,
            },
            base_ref_commit: match &scope {
                ChangeScope::Branch { .. } => Some(BRANCH_BASE.to_owned()),
                _ => None,
            },
            scope,
            files: files
                .iter()
                .map(|(path, status)| ChangeFile {
                    path: (*path).to_owned(),
                    status: (*status).to_owned(),
                })
                .collect(),
        }
    }

    fn task_json(task: &str, prefix: &str) -> serde_json::Value {
        let text = task
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .expect("task contains the requested JSON line");
        serde_json::from_str(text).expect("task line contains valid JSON")
    }

    pub(super) fn original_review(
        scope: ChangeScope,
        paths: &[&str],
    ) -> codepursuit_protocol::ReviewStartedPayload {
        review_payload(prepare_review(&listing(scope, paths), None, None).unwrap())
    }

    fn review_payload(prepared: PreparedReview) -> codepursuit_protocol::ReviewStartedPayload {
        codepursuit_protocol::ReviewStartedPayload {
            turn_id: codepursuit_protocol::TurnId::new("original-turn").unwrap(),
            workspace_id: prepared.workspace_id,
            target: prepared.target,
            task: prepared.task,
            scope: prepared.scope,
            resolved_base: prepared.resolved_base,
            resolved_head: prepared.resolved_head,
            branch: prepared.branch,
            selected_paths: prepared.selected_paths,
            child_session_id: SessionId::new(format!("research-{}", "a".repeat(64))).unwrap(),
            provider: "fixture".to_owned(),
            model: "fixture".to_owned(),
        }
    }

    #[test]
    fn uncommitted_parser_selects_one_scope_and_keeps_options_literal() {
        for command in [
            "/review --uncommitted --workspace linked --path 'pricing dir' check refunds",
            "/review --path 'pricing dir' --workspace linked --uncommitted check refunds",
        ] {
            assert_eq!(
                parse_review_command(command),
                Ok(ParsedReviewCommand {
                    workspace_id: Some(WorkspaceId::new("linked").unwrap()),
                    scope: ReviewScope::Uncommitted,
                    path: Some("pricing dir".to_owned()),
                    focus: Some("check refunds".to_owned()),
                }),
                "{command}"
            );
        }
        for command in [
            "/review --uncommitted --uncommitted",
            "/review --uncommitted --staged",
            "/review --staged --uncommitted",
            "/review --uncommitted --base HEAD",
            "/review --base HEAD --uncommitted",
            "/review --uncommitted --commit HEAD",
            "/review --branch feature --base main --uncommitted",
            "/review --path --uncommitted",
            "/review --workspace --uncommitted",
        ] {
            assert!(parse_review_command(command).is_err(), "{command}");
        }
        let parsed = parse_review_command("/review --path '--uncommitted'").unwrap();
        assert_eq!(parsed.scope, ReviewScope::Single(ChangeScope::Worktree));
        assert_eq!(parsed.path.as_deref(), Some("--uncommitted"));
    }

    #[test]
    fn uncommitted_preparation_and_recheck_preserve_both_statuses_and_original_paths() {
        let staged = listing_with_statuses(
            ChangeScope::Staged,
            &[
                ("pricing/refund.py", "M"),
                ("pricing/rebuilt.txt", "D"),
                ("pricing/staged.rs", "A"),
                ("pricing-extra/outside.rs", "A"),
            ],
        );
        let worktree = listing_with_statuses(
            ChangeScope::Worktree,
            &[
                ("pricing/refund.py", "M"),
                ("pricing/rebuilt.txt", "??"),
                ("pricing/deleted-recreated.txt", "D+??"),
                ("pricing/policy.txt", "??"),
                ("pricing-extra/outside.rs", "M"),
            ],
        );
        let prepared =
            prepare_uncommitted_review(&staged, &worktree, Some("pricing///"), None).unwrap();
        assert_eq!(prepared.scope, "uncommitted");
        assert!(prepared.resolved_base.is_none());
        assert!(prepared.resolved_head.is_none());
        assert_eq!(
            prepared.selected_paths,
            [
                "pricing/deleted-recreated.txt",
                "pricing/policy.txt",
                "pricing/rebuilt.txt",
                "pricing/refund.py",
                "pricing/staged.rs",
            ]
        );
        assert_eq!(
            prepared.untracked_paths,
            [
                "pricing/deleted-recreated.txt",
                "pricing/policy.txt",
                "pricing/rebuilt.txt"
            ]
        );
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([
                ["pricing/deleted-recreated.txt", null, "D+??"],
                ["pricing/policy.txt", null, "??"],
                ["pricing/rebuilt.txt", "D", "??"],
                ["pricing/refund.py", "M", "M"],
                ["pricing/staged.rs", "A", null],
            ])
        );
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root", "path": "pricing"})
        );
        assert!(prepared.task.contains("page its aggregate diff"));
        assert!(prepared.task.contains("staged=true"));
        assert!(prepared.task.contains("staged=false"));
        assert!(prepared.task.contains("D+?? requires both"));
        assert!(
            prepared
                .task
                .contains("Start each finding at the left margin: [F1]")
        );
        assert!(!prepared.task.contains("pricing-extra/outside.rs"));
        assert_eq!(
            prepare_uncommitted_review(&staged, &worktree, Some("pricing/refund.py"), None)
                .unwrap()
                .selected_paths,
            ["pricing/refund.py"]
        );
        assert!(
            prepare_uncommitted_review(&staged, &worktree, Some("pricing-more"), None).is_err()
        );
        assert!(prepare_uncommitted_review(&staged, &worktree, Some("/"), None).is_err());

        let original = review_payload(prepared);
        let new_staged = listing_with_statuses(
            ChangeScope::Staged,
            &[("pricing/policy.txt", "A"), ("pricing/new-sibling.rs", "A")],
        );
        let new_worktree = listing_with_statuses(
            ChangeScope::Worktree,
            &[
                ("pricing/rebuilt.txt", "D+??"),
                ("pricing/refund.py", "M"),
                ("pricing/new-sibling.rs", "M"),
            ],
        );
        let task =
            prepare_uncommitted_recheck(&new_staged, &new_worktree, &original, None).unwrap();
        assert_eq!(
            task_json(&task, "Selected files (JSON): "),
            serde_json::json!([
                ["pricing/deleted-recreated.txt", null, null],
                ["pricing/policy.txt", "A", null],
                ["pricing/rebuilt.txt", null, "D+??"],
                ["pricing/refund.py", null, "M"],
                ["pricing/staged.rs", null, null],
            ])
        );
        assert_eq!(
            task_json(&task, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root"})
        );
        assert!(!task.contains("pricing/new-sibling.rs"));
        assert!(task.contains("each original path"));
        assert!(task.contains("that exact path"));
        assert!(task.contains("[F1 resolved] evidence"));
        assert!(task.contains("[F2 still present] evidence"));
        assert!(task.contains("[F3 unverified] reason"));
    }

    fn decoded_uncommitted_recheck(task: &str) -> Vec<(String, Option<String>, Option<String>)> {
        let files = task_json(task, "Selected files (JSON): ");
        let status_pairs = task
            .lines()
            .find_map(|line| line.strip_prefix("Status pairs (JSON): "))
            .map(|json| serde_json::from_str::<serde_json::Value>(json).unwrap());
        files
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let row = row.as_array().unwrap();
                let path = row[0].as_str().unwrap().to_owned();
                let (staged, worktree) = if let Some(pairs) = &status_pairs {
                    assert_eq!(row.len(), 2);
                    let pair = pairs[row[1].as_u64().unwrap() as usize].as_array().unwrap();
                    assert_eq!(pair.len(), 2);
                    (&pair[0], &pair[1])
                } else {
                    assert_eq!(row.len(), 3);
                    (&row[1], &row[2])
                };
                let status = |value: &serde_json::Value| {
                    if value.is_null() {
                        None
                    } else {
                        Some(value.as_str().unwrap().to_owned())
                    }
                };
                (path, status(staged), status(worktree))
            })
            .collect()
    }

    #[test]
    fn uncommitted_short_recheck_keeps_the_original_task_verbatim() {
        let staged = listing_with_statuses(ChangeScope::Staged, &[("src/refund.py", "M")]);
        let worktree = listing_with_statuses(ChangeScope::Worktree, &[("src/refund.py", "M")]);
        let original =
            review_payload(prepare_uncommitted_review(&staged, &worktree, None, None).unwrap());
        let task = prepare_uncommitted_recheck(&staged, &worktree, &original, None).unwrap();
        assert_eq!(
            task,
            concat!(
                "Recheck this session.\n",
                "Workspace ID (JSON): \"review-test-root\"\n",
                "Scope: Recheck · uncommitted (staged + unstaged + untracked)\n",
                "Selected files (JSON): [[\"src/refund.py\",\"M\",\"M\"]]\n",
                "git.diff arguments: {\"workspace_id\":\"review-test-root\"}\n",
                "Focus: Prior findings.\n",
                "Each row is [path, staged status, worktree status]; null means absent from that plane. The rows are the complete selection. For each original path, use git.diff with that exact path for each plane with a tracked change. Use workspace.read to inspect paths absent from both listings, even if now tracked; do not include new sibling paths. Add staged=true for HEAD-to-index changes and staged=false for index-to-worktree changes; inspect both planes separately when both contain changes. Page each git.diff to EOF with byte_offset=next_byte, the same arguments, path and diff_version. For worktree status ?? or ending in +??, read the untracked file with workspace.read; D+?? requires both the tracked deletion and untracked content. workspace.read is live context, not index evidence. Page workspace.read to EOF with line_start=next_line and the same read_version; if final_line_truncated, use byte_offset=next_byte with that read_version until EOF. Git compares staged changes against the current HEAD, or the empty tree if HEAD is unborn. HEAD, index and Workspace are live and may change. If selected material cannot be read to EOF, report what was incomplete and why.\n",
                "Read relevant contracts or callers. For numbered originals, reuse each ID once, in any order, on its own line at column 1: [F1 resolved] evidence; [F2 still present] evidence; [F3 unverified] reason. Cite current Workspace ID, path, line/diff. Absence or an empty diff does not prove a fix; use unverified if evidence is insufficient. Report new defects on original paths separately without F IDs and explain incomplete material. For unnumbered originals, use their descriptions."
            )
        );
    }

    #[test]
    fn uncommitted_near_limit_initial_can_recheck_original_paths_with_current_statuses() {
        let mut names = (0..204)
            .map(|index| format!("src/review_{index:03}.rs"))
            .collect::<Vec<_>>();
        names.push(format!("src/review_204{}.rs", "x".repeat(20)));
        let initial_entries = names
            .iter()
            .map(|path| (path.as_str(), "M"))
            .collect::<Vec<_>>();
        let mut initial_staged = listing_with_statuses(ChangeScope::Staged, &initial_entries);
        let mut empty_worktree = listing_with_statuses(ChangeScope::Worktree, &[]);
        initial_staged.workspace_id = WorkspaceId::new("primary").unwrap();
        empty_worktree.workspace_id = initial_staged.workspace_id.clone();

        for focus in [None, Some("x")] {
            let initial =
                prepare_uncommitted_review(&initial_staged, &empty_worktree, None, focus).unwrap();
            assert!(initial.task.len() <= MAX_REVIEW_TASK_BYTES);
            assert_eq!(initial.selected_paths, names);
            let original = review_payload(initial);

            let same =
                prepare_uncommitted_recheck(&initial_staged, &empty_worktree, &original, None)
                    .unwrap();
            assert!(same.len() <= MAX_REVIEW_TASK_BYTES);
            assert!(!same.contains("Status pairs (JSON): "));
            let expected_same = names
                .iter()
                .map(|path| (path.clone(), Some("M".to_owned()), None))
                .collect::<Vec<_>>();
            assert_eq!(decoded_uncommitted_recheck(&same), expected_same);

            let mut empty_staged = listing_with_statuses(ChangeScope::Staged, &[]);
            empty_staged.workspace_id = initial_staged.workspace_id.clone();
            let absent =
                prepare_uncommitted_recheck(&empty_staged, &empty_worktree, &original, None)
                    .unwrap();
            assert!(absent.len() <= MAX_REVIEW_TASK_BYTES);
            assert!(!absent.contains("Status pairs (JSON): "));
            let expected_absent = names
                .iter()
                .map(|path| (path.clone(), None, None))
                .collect::<Vec<_>>();
            assert_eq!(decoded_uncommitted_recheck(&absent), expected_absent);
            let exact_focus =
                "x".repeat(MAX_REVIEW_TASK_BYTES - absent.len() + "Prior findings.".len());
            let exact = prepare_uncommitted_recheck(
                &empty_staged,
                &empty_worktree,
                &original,
                Some(&exact_focus),
            )
            .unwrap();
            assert_eq!(exact.len(), MAX_REVIEW_TASK_BYTES);
            assert!(!exact.contains("Status pairs (JSON): "));
            assert_eq!(decoded_uncommitted_recheck(&exact), expected_absent);
            let over = prepare_uncommitted_recheck(
                &empty_staged,
                &empty_worktree,
                &original,
                Some(&(exact_focus + "x")),
            )
            .unwrap();
            assert!(over.len() <= MAX_REVIEW_TASK_BYTES);
            assert!(over.contains("Status pairs (JSON): "));
            assert_eq!(decoded_uncommitted_recheck(&over), expected_absent);

            let states = names
                .iter()
                .enumerate()
                .map(|(index, _)| match index {
                    0 => (Some("D"), Some("??")),
                    1 => (None, Some("D+??")),
                    2 => (None, None),
                    _ => (Some(["M", "A", "D", "T"][index % 4]), Some("D+??")),
                })
                .collect::<Vec<_>>();
            let staged_entries = names
                .iter()
                .zip(&states)
                .filter_map(|(path, (staged, _))| staged.map(|status| (path.as_str(), status)))
                .collect::<Vec<_>>();
            let mut worktree_entries = names
                .iter()
                .zip(&states)
                .filter_map(|(path, (_, worktree))| worktree.map(|status| (path.as_str(), status)))
                .collect::<Vec<_>>();
            worktree_entries.push(("src/new-sibling.rs", "??"));
            let mut current_staged = listing_with_statuses(ChangeScope::Staged, &staged_entries);
            let mut current_worktree =
                listing_with_statuses(ChangeScope::Worktree, &worktree_entries);
            current_staged.workspace_id = initial_staged.workspace_id.clone();
            current_worktree.workspace_id = initial_staged.workspace_id.clone();
            let changed =
                prepare_uncommitted_recheck(&current_staged, &current_worktree, &original, None)
                    .unwrap();
            assert!(changed.len() <= MAX_REVIEW_TASK_BYTES);
            assert!(changed.contains("Status pairs (JSON): "));
            assert!(changed.contains("indices start at 0"));
            assert!(!changed.contains("src/new-sibling.rs"));
            let expected_changed = names
                .iter()
                .zip(&states)
                .map(|(path, (staged, worktree))| {
                    (
                        path.clone(),
                        staged.map(str::to_owned),
                        worktree.map(str::to_owned),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(decoded_uncommitted_recheck(&changed), expected_changed);
        }
    }

    #[test]
    fn uncommitted_long_filtered_paths_compact_only_the_first_row_after_overflow() {
        for (segments, focus_bytes) in [(19, 1_000), (17, 1_600)] {
            let directory = vec!["d".repeat(100); segments].join("/");
            let first = format!("{directory}/a.rs");
            let second = format!("{directory}/b.rs");
            let staged = listing_with_statuses(ChangeScope::Staged, &[(&first, "M")]);
            let worktree =
                listing_with_statuses(ChangeScope::Worktree, &[(&first, "M"), (&second, "??")]);
            let focus = "x".repeat(focus_bytes);
            let root = prepare_uncommitted_review(&staged, &worktree, None, Some(&focus)).unwrap();
            let root_args = task_json(&root.task, "git.diff arguments: ");
            let mut filtered_args = root_args.clone();
            filtered_args["path"] = serde_json::json!(directory);
            let raw_filtered = root.task.replacen(
                &format!("git.diff arguments: {root_args}\n"),
                &format!("git.diff arguments: {filtered_args}\n"),
                1,
            );
            assert!(root.task.len() <= MAX_REVIEW_TASK_BYTES);
            assert!(raw_filtered.len() > MAX_REVIEW_TASK_BYTES);
            let filtered =
                prepare_uncommitted_review(&staged, &worktree, Some(&directory), Some(&focus))
                    .unwrap();
            assert!(filtered.task.len() <= MAX_REVIEW_TASK_BYTES);
            assert_eq!(filtered.selected_paths, [first.as_str(), second.as_str()]);
            assert_eq!(
                task_json(&filtered.task, "Selected files (JSON): "),
                serde_json::json!([[{"suffix": "/a.rs"}, "M", "M"], [second, null, "??"]])
            );
            assert!(filtered.task.contains("prepend git.diff.path"));

            let short = prepare_uncommitted_review(&staged, &worktree, None, Some("x")).unwrap();
            let raw_short = short.task.replacen(
                &format!("git.diff arguments: {root_args}\n"),
                &format!("git.diff arguments: {filtered_args}\n"),
                1,
            );
            let exact_focus = "x".repeat(MAX_REVIEW_TASK_BYTES - raw_short.len() + 1);
            let exact = prepare_uncommitted_review(
                &staged,
                &worktree,
                Some(&directory),
                Some(&exact_focus),
            )
            .unwrap();
            assert_eq!(exact.task.len(), MAX_REVIEW_TASK_BYTES);
            assert_eq!(
                task_json(&exact.task, "Selected files (JSON): ")[0][0],
                serde_json::json!(first)
            );
            let over = prepare_uncommitted_review(
                &staged,
                &worktree,
                Some(&directory),
                Some(&(exact_focus + "x")),
            )
            .unwrap();
            assert_eq!(
                task_json(&over.task, "Selected files (JSON): ")[0][0],
                serde_json::json!({"suffix": "/a.rs"})
            );
        }
    }

    #[test]
    fn uncommitted_task_limits_do_not_hide_large_original_path_lists() {
        let directory = vec!["d".repeat(100); 34].join("/");
        let names = (0..20)
            .map(|n| format!("{directory}/{n:02}.rs"))
            .collect::<Vec<_>>();
        let entries = names
            .iter()
            .map(|name| (name.as_str(), "M"))
            .collect::<Vec<_>>();
        let staged = listing_with_statuses(ChangeScope::Staged, &entries);
        let worktree = listing_with_statuses(ChangeScope::Worktree, &[]);
        let error =
            prepare_uncommitted_review(&staged, &worktree, Some(&directory), None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("maximum is 8192 bytes"));

        let staged = listing_with_statuses(ChangeScope::Staged, &[("a.rs", "M")]);
        let worktree = listing_with_statuses(ChangeScope::Worktree, &[]);
        let original =
            review_payload(prepare_uncommitted_review(&staged, &worktree, None, None).unwrap());
        let short = prepare_uncommitted_recheck(&staged, &worktree, &original, Some("x")).unwrap();
        let exact_focus = "x".repeat(MAX_REVIEW_TASK_BYTES - short.len() + 1);
        assert_eq!(
            prepare_uncommitted_recheck(&staged, &worktree, &original, Some(&exact_focus))
                .unwrap()
                .len(),
            MAX_REVIEW_TASK_BYTES
        );
        let over =
            prepare_uncommitted_recheck(&staged, &worktree, &original, Some(&(exact_focus + "x")))
                .unwrap();
        assert!(over.len() <= MAX_REVIEW_TASK_BYTES);
        assert!(over.contains("Use workspace.read for ??/+??"));
        assert!(
            prepare_uncommitted_recheck(
                &staged,
                &worktree,
                &original,
                Some(&"x".repeat(MAX_REVIEW_TASK_BYTES)),
            )
            .is_err()
        );
    }

    fn review_test_git(root: &std::path::Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("/usr/bin/git")
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "--literal-pathspecs",
                "-c",
                "user.name=CodePursuit Tests",
                "-c",
                "user.email=tests@localhost",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn uncommitted_real_git_preflight_keeps_reversed_diffs_and_rechecks_original_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| review_test_git(root, arguments);
        git(&["init", "--quiet", "--template="]);
        std::fs::create_dir(root.join("pricing")).unwrap();
        std::fs::write(root.join("pricing/refund.py"), "return n * 250\n").unwrap();
        std::fs::write(root.join("pricing/rebuilt.txt"), "old\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "base"]);
        std::fs::write(root.join("pricing/refund.py"), "return n + 250\n").unwrap();
        git(&["add", "pricing/refund.py"]);
        std::fs::write(root.join("pricing/refund.py"), "return n * 250\n").unwrap();
        git(&["rm", "--quiet", "pricing/rebuilt.txt"]);
        std::fs::write(root.join("pricing/rebuilt.txt"), "replacement\n").unwrap();
        std::fs::write(root.join("pricing/policy.txt"), "250 cents per unit\n").unwrap();
        let workspace =
            ManagedWorkspace::open(root, WorkspaceId::new("review-test-root").unwrap()).unwrap();
        let cancel = ProcessCancellation::default();
        let listings = list_review_changes(&workspace, &ReviewScope::Uncommitted, &cancel).unwrap();
        let prepared = listings.prepare(Some("pricing/"), None).unwrap();
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([
                ["pricing/policy.txt", null, "??"],
                ["pricing/rebuilt.txt", "D", "??"],
                ["pricing/refund.py", "M", "M"],
            ])
        );
        let ReviewListings::Uncommitted { staged, worktree } = &listings else {
            panic!("expected both uncommitted listings");
        };
        let staged_refund = staged
            .files
            .iter()
            .find(|file| file.path == "pricing/refund.py")
            .unwrap();
        let worktree_refund = worktree
            .files
            .iter()
            .find(|file| file.path == "pricing/refund.py")
            .unwrap();
        let staged_patch =
            crate::changes::read_workspace_change(&workspace, staged, staged_refund, &cancel)
                .unwrap();
        let worktree_patch =
            crate::changes::read_workspace_change(&workspace, worktree, worktree_refund, &cancel)
                .unwrap();
        assert!(
            staged_patch
                .text
                .contains("-return n * 250\n+return n + 250")
        );
        assert!(
            worktree_patch
                .text
                .contains("-return n + 250\n+return n * 250")
        );
        let original = review_payload(prepared);
        git(&["add", "pricing/refund.py", "pricing/policy.txt"]);
        std::fs::write(root.join("pricing/new-sibling.txt"), "new sibling\n").unwrap();
        let current = list_review_changes(&workspace, &ReviewScope::Uncommitted, &cancel).unwrap();
        let task = current.prepare_recheck(&original, None).unwrap();
        assert_eq!(
            task_json(&task, "Selected files (JSON): "),
            serde_json::json!([
                ["pricing/policy.txt", "A", null],
                ["pricing/rebuilt.txt", "D", "??"],
                ["pricing/refund.py", null, null],
            ])
        );
        assert!(!task.contains("pricing/new-sibling.txt"));
    }

    #[test]
    fn uncommitted_review_301_real_paths_keep_both_layers_out_of_the_task() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| review_test_git(root, arguments);
        git(&["init", "--quiet", "--template="]);
        let middle = "platform_client_module_157_input.py";
        let good = "def amount(n):\n    return n - 5\n";
        std::fs::write(root.join(middle), good).unwrap();
        git(&["add", "--", middle]);
        git(&["commit", "--quiet", "-m", "baseline"]);
        for n in 0..300 {
            let contents = if n == 157 {
                "def amount(n):\n    return n + 5\n"
            } else {
                "def amount(n):\n    return n - 10\n"
            };
            std::fs::write(
                root.join(format!("platform_client_module_{n:03}_input.py")),
                contents,
            )
            .unwrap();
        }
        git(&["add", "--", "."]);
        std::fs::write(root.join(middle), good).unwrap();
        std::fs::write(root.join("trace.log"), "recorded\n").unwrap();
        let workspace = ManagedWorkspace::open(root, WorkspaceId::new("primary").unwrap()).unwrap();
        let cancel = ProcessCancellation::default();
        let listings = list_review_changes(&workspace, &ReviewScope::Uncommitted, &cancel).unwrap();
        let prepared = listings.prepare(None, None).unwrap();
        assert_eq!(prepared.selected_paths.len(), 301);
        assert_eq!(prepared.selected_paths[157], middle);
        assert_eq!(prepared.untracked_paths, ["trace.log"]);
        assert!(prepared.task.len() <= MAX_REVIEW_TASK_BYTES);
        assert!(prepared.task.contains("review-manifest-v1"));
        assert!(!prepared.task.contains(middle));
        let original = review_payload(prepared);
        let recheck = listings.prepare_recheck(&original, None).unwrap();
        assert!(recheck.len() <= MAX_REVIEW_TASK_BYTES);
        assert!(recheck.contains("review-manifest-v1"));
    }

    #[test]
    fn uncommitted_real_git_preflight_accepts_an_unborn_head() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| review_test_git(root, arguments);
        git(&["init", "--quiet", "--template="]);
        std::fs::write(root.join("new.txt"), "staged\n").unwrap();
        git(&["add", "new.txt"]);
        std::fs::write(root.join("new.txt"), "worktree\n").unwrap();
        std::fs::write(root.join("policy.txt"), "untracked\n").unwrap();
        let workspace =
            ManagedWorkspace::open(root, WorkspaceId::new("review-test-root").unwrap()).unwrap();
        let cancel = ProcessCancellation::default();
        let listings = list_review_changes(&workspace, &ReviewScope::Uncommitted, &cancel).unwrap();
        let prepared = listings.prepare(None, None).unwrap();
        assert!(prepared.resolved_base.is_none());
        assert!(prepared.resolved_head.is_none());
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([["new.txt", "A", "M"], ["policy.txt", null, "??"]])
        );
        let ReviewListings::Uncommitted { staged, worktree } = &listings else {
            panic!("expected both uncommitted listings");
        };
        let staged_patch =
            crate::changes::read_workspace_change(&workspace, staged, &staged.files[0], &cancel)
                .unwrap();
        let worktree_patch = crate::changes::read_workspace_change(
            &workspace,
            worktree,
            &worktree.files[0],
            &cancel,
        )
        .unwrap();
        assert!(staged_patch.text.contains("+staged"));
        assert!(worktree_patch.text.contains("-staged\n+worktree"));
    }

    #[test]
    fn parser_preserves_focus_and_literal_path() {
        assert_eq!(
            parse_review_command("/review --base HEAD --path src/lib.rs find auth regressions"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Base("HEAD".to_owned()).into(),
                path: Some("src/lib.rs".to_owned()),
                focus: Some("find auth regressions".to_owned()),
            })
        );
        assert!(parse_review_command("/review --staged --base HEAD").is_err());
        assert!(parse_review_command("/review --unknown").is_err());
    }

    #[test]
    fn selection_preserves_new_reviews_and_parses_continuations() {
        for command in [
            "/review",
            "/review --base HEAD --path 'src dir' inspect --continue literally",
            "/review inspect --branch feature --base main",
            "/review 'unclosed focus is natural language",
        ] {
            assert_eq!(
                parse_review_selection(command),
                parse_review_command(command).map(ReviewSelection::New),
                "{command}"
            );
        }

        let child = format!("research-{}", "a".repeat(64));
        let command = format!(
            "/review  --continue\t'{child}'  inspect --path in the original patch; don't miss \"unfinished"
        );
        assert_eq!(
            parse_review_selection(&command),
            Ok(ReviewSelection::Continue {
                child_session_id: SessionId::new(child).unwrap(),
                focus: "inspect --path in the original patch; don't miss \"unfinished".to_owned(),
            })
        );
    }

    #[test]
    fn continuation_requires_a_canonical_child_and_explicit_bounded_focus() {
        let child = format!("research-{}", "a".repeat(64));
        for command in [
            "/review --continue".to_owned(),
            "/review --continue --path src".to_owned(),
            "/review --continue research-abcd inspect".to_owned(),
            format!("/review --continue research-{} inspect", "A".repeat(64)),
            format!("/review --continue {child}"),
            format!("/review --continue {child} \u{3000}"),
            format!("/review --continue {child} {}", "界".repeat(2731)),
        ] {
            assert!(parse_review_selection(&command).is_err(), "{command}");
        }
        let invalid_id =
            parse_review_selection("/review --continue research-abcd inspect").unwrap_err();
        assert!(invalid_id.contains("canonical research child Session ID"));

        let focus = "界".repeat(2730) + "aa";
        assert_eq!(focus.len(), MAX_REVIEW_TASK_BYTES);
        assert!(matches!(
            parse_review_selection(&format!("/review --continue {child} {focus}")),
            Ok(ReviewSelection::Continue { focus: parsed, .. }) if parsed == focus
        ));
    }

    #[test]
    fn continuation_rejects_options_in_place_of_focus_and_mixed_first_options() {
        let child = format!("research-{}", "b".repeat(64));
        for option in [
            "--workspace linked",
            "--path src",
            "--staged",
            "--base main",
            "--commit HEAD",
            "--branch topic --merge-base main",
            "--continue other",
        ] {
            let after_child = format!("/review --continue {child} {option} inspect");
            assert!(
                parse_review_selection(&after_child).is_err(),
                "{after_child}"
            );
            let before_continue = format!("/review {option} --continue {child} inspect");
            assert!(
                parse_review_selection(&before_continue).is_err(),
                "{before_continue}"
            );
        }
    }

    #[test]
    fn recheck_parses_the_same_child_syntax_with_optional_bounded_focus() {
        let child = format!("research-{}", "b".repeat(64));
        for suffix in ["", " \u{3000}"] {
            assert_eq!(
                parse_review_selection(&format!("/review --recheck '{child}'{suffix}")),
                Ok(ReviewSelection::Recheck {
                    child_session_id: SessionId::new(child.clone()).unwrap(),
                    focus: None,
                })
            );
        }
        let focus = "界".repeat(2730) + "aa";
        assert_eq!(focus.len(), MAX_REVIEW_TASK_BYTES);
        assert_eq!(
            parse_review_selection(&format!("/review --recheck \"{child}\"  {focus}  ")),
            Ok(ReviewSelection::Recheck {
                child_session_id: SessionId::new(child.clone()).unwrap(),
                focus: Some(focus),
            })
        );
        assert!(matches!(
            parse_review_selection(&format!("/review --recheck {child} inspect --path literally")),
            Ok(ReviewSelection::Recheck { focus: Some(focus), .. }) if focus == "inspect --path literally"
        ));
        for command in [
            "/review --recheck".to_owned(),
            "/review --recheck --path src".to_owned(),
            "/review --recheck 'unclosed".to_owned(),
            "/review --recheck research-abcd".to_owned(),
            format!("/review --recheck research-{}", "A".repeat(64)),
            format!("/review --recheck {child} --staged"),
            format!("/review --path src --recheck {child}"),
            format!("/review --recheck {child} {}", "界".repeat(2731)),
        ] {
            assert!(parse_review_selection(&command).is_err(), "{command}");
        }
    }

    #[test]
    fn status_accepts_only_a_canonical_child_without_focus_or_options() {
        let child = format!("research-{}", "b".repeat(64));
        for suffix in ["", " \u{3000}"] {
            assert_eq!(
                parse_review_selection(&format!("/review --status '{child}'{suffix}")),
                Ok(ReviewSelection::Status {
                    child_session_id: SessionId::new(child.clone()).unwrap(),
                })
            );
        }
        for command in [
            "/review --status".to_owned(),
            "/review --status --path src".to_owned(),
            "/review --status 'unclosed".to_owned(),
            "/review --status research-abcd".to_owned(),
            format!("/review --status research-{}", "A".repeat(64)),
            format!("/review --status {child} inspect"),
            format!("/review --status {child} --staged"),
            format!("/review --status {child} {child}"),
            format!("/review --workspace root --status {child}"),
            format!("/review --status={child}"),
        ] {
            assert!(parse_review_selection(&command).is_err(), "{command}");
        }
        assert!(
            parse_review_selection("/review --status research-abcd")
                .unwrap_err()
                .contains("canonical research child Session ID")
        );
        assert_eq!(
            parse_review_selection(&format!("/review --status {child} extra")).unwrap_err(),
            "/review --status accepts only one research child Session ID"
        );
        assert!(matches!(
            parse_review_selection("/review inspect --status literally"),
            Ok(ReviewSelection::New(ParsedReviewCommand { focus: Some(focus), .. }))
                if focus == "inspect --status literally"
        ));
    }

    #[test]
    fn continuation_and_recheck_keep_the_same_validation_errors() {
        let child = format!("research-{}", "b".repeat(64));
        let cases = [
            (
                "".to_owned(),
                "/review --continue requires one research child Session ID".to_owned(),
            ),
            (
                "--path src".to_owned(),
                "/review --continue requires one research child Session ID".to_owned(),
            ),
            (
                "'unclosed".to_owned(),
                "/review --continue has an unclosed quote or trailing escape".to_owned(),
            ),
            (
                "research-abcd".to_owned(),
                "child_session_id must be a canonical research child Session ID".to_owned(),
            ),
            (
                format!("{child} --staged"),
                "/review --continue does not accept other options; provide a focus after the child ID".to_owned(),
            ),
            (
                format!("{child} {}", "界".repeat(2731)),
                "/review --continue focus must be at most 8192 UTF-8 bytes".to_owned(),
            ),
        ];
        for (suffix, error) in cases {
            assert_eq!(
                parse_review_selection(&format!("/review --continue {suffix}")).unwrap_err(),
                error
            );
            assert_eq!(
                parse_review_selection(&format!("/review --recheck {suffix}")).unwrap_err(),
                error.replace("--continue", "--recheck")
            );
        }
        assert_eq!(
            parse_review_selection(&format!("/review --continue {child}")).unwrap_err(),
            "/review --continue requires a nonempty focus"
        );
    }

    #[test]
    fn parser_selects_branch_comparison_with_options_in_either_order() {
        for (command, comparison) in [
            (
                "/review --branch feature~1 --base origin/main --workspace linked --path 'src dir' inspect auth",
                ReviewComparisonMode::Exact,
            ),
            (
                "/review --path 'src dir' --base origin/main --workspace linked --branch feature~1 inspect auth",
                ReviewComparisonMode::Exact,
            ),
            (
                "/review --branch 'feature~1' --merge-base 'origin/main' --workspace linked --path 'src dir' inspect auth",
                ReviewComparisonMode::MergeBase,
            ),
            (
                "/review --path 'src dir' --merge-base origin/main --workspace linked --branch feature~1 inspect auth",
                ReviewComparisonMode::MergeBase,
            ),
        ] {
            assert_eq!(
                parse_review_command(command),
                Ok(ParsedReviewCommand {
                    workspace_id: Some(WorkspaceId::new("linked").unwrap()),
                    scope: ChangeScope::Branch {
                        head: "feature~1".to_owned(),
                        base: "origin/main".to_owned(),
                        comparison,
                    }
                    .into(),
                    path: Some("src dir".to_owned()),
                    focus: Some("inspect auth".to_owned()),
                }),
                "{command}"
            );
        }
        assert_eq!(
            parse_review_command("/review --base origin/main inspect auth")
                .unwrap()
                .scope,
            ReviewScope::Single(ChangeScope::Base("origin/main".to_owned()))
        );
        assert_eq!(
            parse_review_command("/review inspect --branch feature --base main")
                .unwrap()
                .focus,
            Some("inspect --branch feature --base main".to_owned())
        );
    }

    #[test]
    fn parser_rejects_incomplete_duplicate_and_conflicting_branch_scopes() {
        for command in [
            "/review --branch",
            "/review --branch '' --base main",
            "/review --branch --base main",
            "/review --branch feature",
            "/review --branch feature inspect auth --base main",
            "/review --merge-base",
            "/review --merge-base '' --branch feature",
            "/review --merge-base --branch feature",
            "/review --merge-base main",
            "/review --workspace --branch feature --base main",
            "/review --path --merge-base main --branch feature",
            "/review --branch 'unfinished --base main",
            "/review --branch feature --base main --branch other",
            "/review --branch feature --base main --base other",
            "/review --branch feature --base main --merge-base other",
            "/review --merge-base main --base other --branch feature",
            "/review --branch feature --staged --base main",
            "/review --staged --base main --branch feature",
            "/review --base main --branch feature --staged",
            "/review --branch feature --commit HEAD --base main",
            "/review --commit HEAD --merge-base main --branch feature",
            "/review --merge-base main --branch feature --commit HEAD",
        ] {
            assert!(parse_review_command(command).is_err(), "{command}");
        }
    }

    #[test]
    fn parser_selects_commit_with_workspace_path_and_focus() {
        for command in [
            "/review --commit 'release~1' --workspace linked --path 'src dir' inspect auth",
            "/review --path 'src dir' --workspace linked --commit release~1 inspect auth",
        ] {
            assert_eq!(
                parse_review_command(command),
                Ok(ParsedReviewCommand {
                    workspace_id: Some(WorkspaceId::new("linked").unwrap()),
                    scope: ChangeScope::Commit("release~1".to_owned()).into(),
                    path: Some("src dir".to_owned()),
                    focus: Some("inspect auth".to_owned()),
                }),
                "{command}"
            );
        }
        for command in [
            "/review --commit",
            "/review --commit ''",
            "/review --commit --path src",
            "/review --workspace --commit HEAD",
            "/review --base --commit HEAD",
            "/review --path --commit HEAD",
            "/review --commit 'unfinished",
            "/review --commit HEAD --staged",
            "/review --staged --commit HEAD",
            "/review --commit HEAD --base main",
            "/review --base main --commit HEAD",
            "/review --commit HEAD --commit main",
        ] {
            assert!(parse_review_command(command).is_err(), "{command}");
        }
        assert_eq!(
            parse_review_command("/review inspect --commit HEAD")
                .unwrap()
                .focus,
            Some("inspect --commit HEAD".to_owned())
        );
    }

    #[test]
    fn parser_selects_one_workspace_and_preserves_natural_focus() {
        for command in [
            "/review --workspace linked --staged --path src check auth",
            "/review --path src --staged --workspace 'linked' check auth",
        ] {
            assert_eq!(
                parse_review_command(command),
                Ok(ParsedReviewCommand {
                    workspace_id: Some(WorkspaceId::new("linked").unwrap()),
                    scope: ChangeScope::Staged.into(),
                    path: Some("src".to_owned()),
                    focus: Some("check auth".to_owned()),
                }),
                "{command}"
            );
        }
        assert_eq!(
            parse_review_command("/review inspect --workspace linked 'unfinished"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Worktree.into(),
                path: None,
                focus: Some("inspect --workspace linked 'unfinished".to_owned()),
            })
        );
        for command in [
            "/review --workspace",
            "/review --workspace ''",
            "/review --workspace '   '",
            "/review --workspace --path src",
            "/review --workspace 'unfinished",
            "/review --workspace trailing\\",
            "/review --workspace linked --workspace linked",
        ] {
            assert!(parse_review_command(command).is_err(), "{command}");
        }
    }

    #[test]
    fn parser_decodes_one_quoted_or_escaped_path_and_continues_with_options() {
        for (command, path) in [
            (
                r#"/review --base HEAD --path "billing dir" 检查退款"#,
                "billing dir",
            ),
            (
                r#"/review --path "billing dir" --base HEAD 检查退款"#,
                "billing dir",
            ),
            (
                "/review --path 'billing dir' --base HEAD 检查退款",
                "billing dir",
            ),
            (
                r"/review --path billing\ dir --base HEAD 检查退款",
                "billing dir",
            ),
            (
                "/review --path '账 单'/退款.rs --base HEAD 检查退款",
                "账 单/退款.rs",
            ),
            (
                r#"/review --path "billing \"dir\"" --base HEAD 检查退款"#,
                "billing \"dir\"",
            ),
        ] {
            assert_eq!(
                parse_review_command(command),
                Ok(ParsedReviewCommand {
                    workspace_id: None,
                    scope: ChangeScope::Base("HEAD".to_owned()).into(),
                    path: Some(path.to_owned()),
                    focus: Some("检查退款".to_owned()),
                }),
                "{command}"
            );
        }
        assert_eq!(
            parse_review_command("/review --path #billing --staged"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Staged.into(),
                path: Some("#billing".to_owned()),
                focus: None,
            })
        );
        assert_eq!(
            parse_review_command("/review --path 'billing*/$HOME' 检查退款"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Worktree.into(),
                path: Some("billing*/$HOME".to_owned()),
                focus: Some("检查退款".to_owned()),
            })
        );
    }

    #[test]
    fn parser_preserves_natural_language_focus_after_multiple_whitespace() {
        assert_eq!(
            parse_review_command("/review  --path\t'账 单'　--staged \t don't   miss \"unfinished"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Staged.into(),
                path: Some("账 单".to_owned()),
                focus: Some("don't   miss \"unfinished".to_owned()),
            })
        );
        assert_eq!(
            parse_review_command("/review 'unclosed focus is natural language"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Worktree.into(),
                path: None,
                focus: Some("'unclosed focus is natural language".to_owned()),
            })
        );
    }

    #[test]
    fn parser_reports_invalid_option_values_and_conflicting_options() {
        for command in [
            "/review --path",
            "/review --path ''",
            "/review --path \"\"",
            "/review --path --staged",
            "/review --base",
            "/review --base ''",
        ] {
            let error = parse_review_command(command).unwrap_err();
            assert!(error.contains("requires one"), "{command}: {error}");
        }
        for command in [
            "/review --path 'unfinished",
            "/review --path \"unfinished",
            "/review --path trailing\\",
            "/review --base 'unfinished",
        ] {
            let error = parse_review_command(command).unwrap_err();
            assert!(
                error.contains("unclosed quote or trailing escape"),
                "{command}: {error}"
            );
        }
        for command in [
            "/review --path src --path other",
            "/review --path 'billing dir' --unknown",
            "/review --path 'billing dir' --base HEAD --staged",
        ] {
            assert!(parse_review_command(command).is_err(), "{command}");
        }
        assert_eq!(
            parse_review_command("/review --path '--staged'"),
            Ok(ParsedReviewCommand {
                workspace_id: None,
                scope: ChangeScope::Worktree.into(),
                path: Some("--staged".to_owned()),
                focus: None,
            })
        );
    }

    #[test]
    fn path_selection_matches_a_file_or_directory_without_prefix_collisions() {
        let paths = ["pricing/a.rs", "pricing/b.rs", "pricing-extra/c.rs"];
        for scope in [
            ChangeScope::Worktree,
            ChangeScope::Staged,
            ChangeScope::Base(COMMIT_PARENT.to_owned()),
        ] {
            let listing = listing(scope, &paths);
            for (requested, expected_filter, selected) in [
                (Some("pricing/"), Some("pricing"), &paths[..2]),
                (Some("pricing/b.rs"), Some("pricing/b.rs"), &paths[1..2]),
                (Some("."), None, &paths[..]),
                (None, None, &paths[..]),
            ] {
                let review = prepare_review(&listing, requested, None).unwrap();
                assert_eq!(review.selected_paths, selected);
                let arguments = task_json(&review.task, "git.diff arguments: ");
                assert_eq!(
                    arguments.get("path").and_then(|v| v.as_str()),
                    expected_filter
                );
            }
            assert!(prepare_review(&listing, Some("missing"), None).is_err());
            assert!(prepare_review(&listing, Some("../pricing"), None).is_err());
        }
    }

    #[test]
    fn filtered_long_paths_compact_one_entry_and_keep_the_task_limit() {
        let directory = vec!["d".repeat(250); 13].join("/");
        let names = [
            format!("{directory}/{}.rs", "a".repeat(134)),
            format!("{directory}/{}.rs", "b".repeat(134)),
        ];
        assert!(names.iter().all(|name| name.len() == 3400));
        let changes = listing_with_statuses(
            ChangeScope::Staged,
            &[(names[0].as_str(), "M"), (names[1].as_str(), "A")],
        );
        let requested = format!("{directory}///");
        let prepared = prepare_review(&changes, Some(&requested), None).unwrap();
        assert!(prepared.task.len() <= MAX_REVIEW_TASK_BYTES);
        assert_eq!(prepared.selected_paths, names);
        assert!(prepared.untracked_paths.is_empty());
        assert_eq!(prepared.task.matches(directory.as_str()).count(), 2);
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: ")["path"],
            directory
        );
        let files = task_json(&prepared.task, "Selected files (JSON): ");
        assert_eq!(
            files,
            serde_json::json!([
                {"suffix": names[0].strip_prefix(directory.as_str()).unwrap(), "status": "M"},
                {"path": names[1], "status": "A"},
            ])
        );
        assert!(prepared.task.contains("Path = git.diff.path + suffix."));

        let many = (0..20)
            .map(|index| format!("{directory}/{index:03}{}.rs", "z".repeat(131)))
            .collect::<Vec<_>>();
        assert!(many.iter().all(|name| name.len() == 3400));
        let paths = many.iter().map(String::as_str).collect::<Vec<_>>();
        let too_many = listing(ChangeScope::Staged, &paths);
        let error = prepare_review(&too_many, Some(&directory), None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("maximum is 8192 bytes"));

        let focus = "x".repeat(MAX_REVIEW_TASK_BYTES);
        let error = prepare_review(&changes, Some(&directory), Some(&focus)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("maximum is 8192 bytes"));
    }

    #[test]
    fn filtered_short_paths_preserve_old_limit_and_compact_only_when_needed() {
        for (scope, file, requested) in [
            (ChangeScope::Worktree, "x", "x"),
            (ChangeScope::Staged, "pricing/a.rs", "pricing/"),
            (
                ChangeScope::Base(COMMIT_PARENT.to_owned()),
                "账单\"\n/new\t\"退款.rs",
                "账单\"\n/",
            ),
        ] {
            let changes = listing(scope, &[file]);
            let prefix = requested.trim_end_matches('/');
            let root = prepare_review(&changes, None, Some("x")).unwrap();
            let root_args = task_json(&root.task, "git.diff arguments: ");
            let mut filtered_args = root_args.clone();
            filtered_args["path"] = serde_json::json!(prefix);
            let old_short =
                root.task.len() + filtered_args.to_string().len() - root_args.to_string().len();
            let focus = "x".repeat(MAX_REVIEW_TASK_BYTES - old_short + 1);
            let root = prepare_review(&changes, None, Some(&focus)).unwrap();
            let old_task = root.task.replacen(
                &format!("git.diff arguments: {root_args}\n"),
                &format!("git.diff arguments: {filtered_args}\n"),
                1,
            );
            assert_eq!(old_task.len(), MAX_REVIEW_TASK_BYTES);
            let prepared = prepare_review(&changes, Some(requested), Some(&focus)).unwrap();
            assert_eq!(prepared.task, old_task);

            let compact_focus = focus + "x";
            let compact = prepare_review(&changes, Some(requested), Some(&compact_focus)).unwrap();
            let files = task_json(&compact.task, "Selected files (JSON): ");
            assert_eq!(
                files,
                serde_json::json!([{"suffix": file.strip_prefix(prefix).unwrap(), "status": "M"}])
            );
            assert!(compact.task.contains("Path = git.diff.path + suffix."));
            assert_eq!(compact.selected_paths, [file]);
        }
    }

    #[test]
    fn absolute_root_path_is_rejected_before_relative_path_normalization() {
        let listing = listing(ChangeScope::Worktree, &["src/lib.rs", "src2/lib.rs"]);
        for requested in ["/", "///"] {
            let error = prepare_review(&listing, Some(requested), None).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{requested}");
        }
        assert_eq!(
            prepare_review(&listing, Some("src/"), None)
                .unwrap()
                .selected_paths,
            vec!["src/lib.rs"]
        );
        assert_eq!(
            prepare_review(&listing, Some("."), None)
                .unwrap()
                .selected_paths,
            vec!["src/lib.rs", "src2/lib.rs"]
        );
    }

    #[test]
    fn quoted_directory_preparation_preserves_selected_paths_and_statuses_as_json() {
        let listing = listing_with_statuses(
            ChangeScope::Worktree,
            &[
                ("billing dir/app.rs", "M"),
                ("billing dir/new,\n退款.rs", "??"),
                ("billing dir/recreated.rs", "D+??"),
                ("billing directory/other.rs", "M"),
            ],
        );
        let ParsedReviewCommand { path, focus, .. } =
            parse_review_command("/review --path \"billing dir\" 检查退款").unwrap();
        let prepared = prepare_review(&listing, path.as_deref(), focus.as_deref()).unwrap();
        assert_eq!(
            prepared.selected_paths,
            vec![
                "billing dir/app.rs",
                "billing dir/new,\n退款.rs",
                "billing dir/recreated.rs",
            ]
        );
        assert_eq!(
            prepared.untracked_paths,
            ["billing dir/new,\n退款.rs", "billing dir/recreated.rs"]
        );
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([
                {"path": "billing dir/app.rs", "status": "M"},
                {"path": "billing dir/new,\n退款.rs", "status": "??"},
                {"path": "billing dir/recreated.rs", "status": "D+??"},
            ])
        );
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root", "staged": false, "path": "billing dir"})
        );
        assert_eq!(prepared.workspace_id.as_str(), "review-test-root");
        assert!(prepared.task.contains("workspace_id=\"review-test-root\""));
        assert!(
            prepared.task.contains(
                "Page to EOF with byte_offset=next_byte, same arguments and diff_version"
            )
        );
        assert!(prepared.task.contains("D+?? requires both"));
        assert!(
            prepared
                .task
                .contains("read the live untracked file with workspace.read")
        );
        assert!(prepared.task.contains("line_start=next_line"));
        assert!(prepared.task.contains("byte_offset=next_byte"));
        assert!(prepared.task.contains("read_version"));
        assert!(prepared.task.contains("diff_version"));
        assert!(!prepared.task.contains("git.glob"));
    }

    #[test]
    fn only_mutable_reviews_request_consecutive_top_level_finding_ids() {
        for scope in [
            ChangeScope::Worktree,
            ChangeScope::Staged,
            ChangeScope::Base(COMMIT_PARENT.to_owned()),
        ] {
            let task = prepare_review(&listing(scope, &["billing.py"]), None, None)
                .unwrap()
                .task;
            assert!(task.contains("Start each finding at the left margin: [F1]"));
            assert!(task.contains("then [F2], etc."));
            assert!(task.contains("Number consecutively from F1, without bullets or headings"));
            assert!(task.contains("relative file path, line references and evidence"));
        }
        for scope in [
            ChangeScope::Commit("HEAD".to_owned()),
            ChangeScope::Branch {
                head: "feature".to_owned(),
                base: "main".to_owned(),
                comparison: ReviewComparisonMode::Exact,
            },
        ] {
            let task = prepare_review(&listing(scope, &["billing.py"]), None, None)
                .unwrap()
                .task;
            assert!(task.contains(REVIEW_FINDINGS));
            assert!(!task.contains("[F1]"));
        }
    }

    #[test]
    fn task_uses_index_diff_for_staged_and_resolved_commit_for_base() {
        let staged = listing_with_statuses(ChangeScope::Staged, &[("new file.rs", "A")]);
        let prepared = prepare_review(&staged, None, None).unwrap();
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([{"path": "new file.rs", "status": "A"}])
        );
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root", "staged": true})
        );
        assert!(prepared.task.contains("index diff"));
        assert!(
            prepared
                .task
                .contains("workspace.read provides live Workspace context")
        );
        assert!(!prepared.task.contains("status ??"));
        assert!(!prepared.task.contains("git.glob"));

        let mut base = listing_with_statuses(
            ChangeScope::Base("main".to_owned()),
            &[("file.rs", "M"), ("recreated.rs", "D+??"), ("new.rs", "??")],
        );
        let commit = "0123456789abcdef0123456789abcdef01234567";
        base.base_commit = Some(commit.to_owned());
        let prepared = prepare_review(&base, None, None).unwrap();
        assert!(prepared.branch.is_none());
        assert_eq!(prepared.resolved_base.as_deref(), Some(commit));
        assert_eq!(prepared.resolved_head, None);
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root", "staged": false, "base": commit})
        );
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([
                {"path": "file.rs", "status": "M"},
                {"path": "recreated.rs", "status": "D+??"},
                {"path": "new.rs", "status": "??"},
            ])
        );
    }

    #[test]
    fn recheck_keeps_original_paths_and_uses_current_selected_material() {
        let original = original_review(
            ChangeScope::Worktree,
            &[
                "billing/refund.py",
                "billing/now tracked.rs",
                "billing/gone\nfile.rs",
                "billing/new.rs",
            ],
        );
        let listing = listing_with_statuses(
            ChangeScope::Worktree,
            &[
                ("unrelated/new.rs", "??"),
                ("billing/new.rs", "??"),
                ("billing/refund.py", "D+??"),
            ],
        );
        let task = prepare_review_recheck(&listing, &original, Some("  Check refund  ")).unwrap();
        assert!(task.contains(&format!("Scope: Recheck · {}\n", original.target)));
        assert_eq!(
            task_json(&task, "Selected files (JSON): "),
            serde_json::json!([["billing/refund.py", "D+??"], ["billing/new.rs", "??"],])
        );
        assert_eq!(
            task_json(&task, "Absent from preflight listing (JSON): "),
            serde_json::json!(["billing/now tracked.rs", "billing/gone\nfile.rs"])
        );
        assert!(!task.contains("Original paths (JSON): "));
        assert_eq!(task.matches("billing/refund.py").count(), 1);
        assert_eq!(task.matches("billing/now tracked.rs").count(), 1);
        assert!(!task.contains("unrelated/new.rs"));
        assert!(task.contains("Focus: Check refund\n"));
        assert!(task.contains("D+?? needs both"));
        assert!(task.contains("and absent paths, even if now tracked"));
        assert!(task.contains("Page git.diff one exact original path at a time to EOF"));
        assert!(task.contains("Read relevant contracts or callers"));
        assert!(task.contains("[F1 resolved] evidence"));
        assert!(task.contains("[F2 still present] evidence"));
        assert!(task.contains("[F3 unverified] reason"));
        assert!(task.contains("reuse each ID once, in any order, on its own line at column 1"));
        assert!(task.contains("new defects on original paths separately without F IDs"));
        assert!(task.contains("For unnumbered originals, use their descriptions"));
        assert!(task.contains("Absence or an empty diff does not prove a fix"));
    }

    #[test]
    fn recheck_empty_listing_retains_paths_and_distinguishes_index_from_live_content() {
        let original = original_review(ChangeScope::Staged, &["billing/refund.py"]);
        let listing = listing_with_statuses(ChangeScope::Staged, &[("other.rs", "A")]);
        let task = prepare_review_recheck(&listing, &original, None).unwrap();
        assert_eq!(
            task_json(&task, "Selected files (JSON): "),
            serde_json::json!([])
        );
        assert_eq!(
            task_json(&task, "Absent from preflight listing (JSON): "),
            serde_json::json!(["billing/refund.py"])
        );
        assert_eq!(
            task_json(&task, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root", "staged": true})
        );
        assert!(task.contains("Inspect index diffs, including absent paths"));
        assert!(task.contains("workspace.read is live context, not index evidence"));
        assert!(task.contains("unverified if evidence is insufficient"));
        assert!(!task.contains("other.rs"));
    }

    #[test]
    fn recheck_keeps_the_fixed_base_and_checks_the_complete_task_budget() {
        let original = original_review(
            ChangeScope::Base(COMMIT_PARENT.to_owned()),
            &["billing/refund.py"],
        );
        let listing = listing_with_statuses(ChangeScope::Base(COMMIT_PARENT.to_owned()), &[]);
        let short = prepare_review_recheck(&listing, &original, Some("x")).unwrap();
        assert_eq!(
            task_json(&short, "git.diff arguments: "),
            serde_json::json!({"workspace_id": "review-test-root", "staged": false, "base": COMMIT_PARENT})
        );
        assert!(short.contains("and absent paths, even if now tracked"));
        let focus_size = MAX_REVIEW_TASK_BYTES - short.len() + 1;
        let exact = "x".repeat(focus_size);
        assert_eq!(
            prepare_review_recheck(&listing, &original, Some(&exact))
                .unwrap()
                .len(),
            MAX_REVIEW_TASK_BYTES
        );
        let error = prepare_review_recheck(&listing, &original, Some(&(exact + "x"))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("maximum is 8192 bytes"));
    }

    #[test]
    fn recheck_accepts_the_140_path_review_near_the_task_limit() {
        let names = (0..140)
            .map(|index| format!("billing/review_{index:03}.rs"))
            .collect::<Vec<_>>();
        let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
        for scope in [
            ChangeScope::Worktree,
            ChangeScope::Staged,
            ChangeScope::Base(COMMIT_PARENT.to_owned()),
        ] {
            let listing = listing(scope.clone(), &paths);
            prepare_review(&listing, None, None).unwrap();
            let original = original_review(scope, &paths);
            prepare_review_recheck(&listing, &original, None).unwrap();
            prepare_review_recheck(&listing, &original, Some("x")).unwrap();
        }
    }

    #[test]
    fn recheck_accepts_the_two_long_staged_paths_near_the_task_limit() {
        let prefix = format!("{}/", "d".repeat(250)).repeat(13);
        let names = [
            format!("{prefix}{}.rs", "a".repeat(134)),
            format!("{prefix}{}.rs", "b".repeat(134)),
        ];
        assert!(names.iter().all(|path| path.len() == 3400));
        let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
        let listing = listing(ChangeScope::Staged, &paths);
        prepare_review(&listing, None, None).unwrap();
        prepare_review(&listing, None, Some("x")).unwrap();
        let original = original_review(ChangeScope::Staged, &paths);
        for focus in [None, Some("x")] {
            let task = prepare_review_recheck(&listing, &original, focus).unwrap();
            assert_eq!(
                task_json(&task, "Selected files (JSON): "),
                serde_json::json!([[names[0].as_str(), "M"], [names[1].as_str(), "M"]])
            );
        }
    }

    #[test]
    fn initial_and_recheck_keep_the_previous_maximum_long_path_selections() {
        // At the previous prompts' exact 8192-byte initial limit, these two-path
        // selections also admitted rechecks with both default and short focus.
        for (scope, depth, leaf, extra) in [
            (ChangeScope::Staged, 13, 134, 3),
            (ChangeScope::Worktree, 13, 35, 4),
            (ChangeScope::Base(COMMIT_PARENT.to_owned()), 12, 221, 3),
        ] {
            let prefix = format!("{}/", "d".repeat(250)).repeat(depth);
            let names = [
                format!("{prefix}{}.rs", "a".repeat(leaf)),
                format!("{prefix}{}.rs", "b".repeat(leaf + extra)),
            ];
            let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
            let current = listing(scope.clone(), &paths);
            let prepared = prepare_review(&current, None, None).unwrap();
            assert_eq!(prepared.selected_paths, names);
            let original = original_review(scope, &paths);
            for focus in [None, Some("x")] {
                let task = prepare_review_recheck(&current, &original, focus).unwrap();
                for path in &paths {
                    assert_eq!(task.matches(*path).count(), 1);
                }
            }
        }
    }

    #[test]
    fn recheck_accepts_long_worktree_and_base_paths_near_the_task_limit() {
        for (label, scope, depth, leaf) in [
            ("worktree", ChangeScope::Worktree, 13, 35),
            ("base", ChangeScope::Base(COMMIT_PARENT.to_owned()), 12, 221),
        ] {
            let prefix = format!("{}/", "d".repeat(250)).repeat(depth);
            let names = [
                format!("{prefix}{}.rs", "a".repeat(leaf)),
                format!("{prefix}{}.rs", "b".repeat(leaf)),
            ];
            let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
            let listing = listing(scope.clone(), &paths);
            prepare_review(&listing, None, None).unwrap();
            prepare_review(&listing, None, Some("x")).unwrap();
            let original = original_review(scope, &paths);
            for focus in [None, Some("x")] {
                let task = prepare_review_recheck(&listing, &original, focus)
                    .unwrap_or_else(|error| panic!("{label} recheck with {focus:?}: {error}"));
                assert_eq!(
                    task_json(&task, "Selected files (JSON): "),
                    serde_json::json!([[names[0].as_str(), "M"], [names[1].as_str(), "M"]])
                );
            }
        }
    }

    #[test]
    fn recheck_accepts_near_limit_original_selections_after_status_changes() {
        let names = (0..160)
            .map(|index| format!("billing/review_{index:03}.rs"))
            .collect::<Vec<_>>();
        for scope in [
            ChangeScope::Worktree,
            ChangeScope::Staged,
            ChangeScope::Base(COMMIT_PARENT.to_owned()),
        ] {
            let paths = (1..=names.len())
                .rev()
                .find_map(|count| {
                    let paths = names[..count]
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>();
                    prepare_review(&listing(scope.clone(), &paths), None, None).ok()?;
                    Some(paths)
                })
                .unwrap();
            let current_status = if scope == ChangeScope::Staged {
                "A"
            } else {
                "D+??"
            };
            let files = paths
                .iter()
                .map(|path| (*path, current_status))
                .collect::<Vec<_>>();
            let current = listing_with_statuses(scope.clone(), &files);
            let original = original_review(scope, &paths);
            let task = prepare_review_recheck(&current, &original, None).unwrap();
            assert_eq!(
                task_json(&task, "Selected files (JSON): ")
                    .as_array()
                    .unwrap()
                    .len(),
                paths.len()
            );
        }
    }

    #[test]
    fn recheck_encodes_each_path_once_when_the_initial_review_nearly_fills_the_budget() {
        let names = (0..130)
            .map(|index| format!("billing/review_{index:03}.rs"))
            .collect::<Vec<_>>();
        let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
        let listing = listing(ChangeScope::Worktree, &paths);
        let mut original = original_review(ChangeScope::Worktree, &paths);
        let short = prepare_review(&listing, None, Some("x")).unwrap();
        let focus_size = MAX_REVIEW_TASK_BYTES - 2 - short.task.len() + 1;
        original.task = prepare_review(&listing, None, Some(&"x".repeat(focus_size)))
            .unwrap()
            .task;
        assert_eq!(original.task.len(), MAX_REVIEW_TASK_BYTES - 2);

        let task = prepare_review_recheck(&listing, &original, None).unwrap();
        assert_eq!(
            task_json(&task, "Selected files (JSON): ")
                .as_array()
                .unwrap()
                .len(),
            names.len()
        );
        for path in names {
            assert_eq!(task.matches(path.as_str()).count(), 1, "{path}");
        }
    }

    #[test]
    fn commit_task_pins_parent_and_head_for_selected_root_and_paths() {
        let mut listing = listing_with_statuses(
            ChangeScope::Commit("release~1".to_owned()),
            &[
                ("src dir/new.rs", "A"),
                ("src dir/old.rs", "D"),
                ("other.rs", "M"),
            ],
        );
        listing.workspace_id = WorkspaceId::new("linked").unwrap();
        let prepared = prepare_review(&listing, Some("src dir///"), Some("check auth")).unwrap();
        assert_eq!(prepared.scope, "commit");
        assert!(prepared.branch.is_none());
        assert_eq!(prepared.resolved_base.as_deref(), Some(COMMIT_PARENT));
        assert_eq!(prepared.resolved_head.as_deref(), Some(COMMIT_HEAD));
        assert_eq!(
            prepared.target,
            format!("commit {COMMIT_HEAD} (first parent {COMMIT_PARENT})")
        );
        assert_eq!(
            prepared.selected_paths,
            ["src dir/new.rs", "src dir/old.rs"]
        );
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([
                {"path": "src dir/new.rs", "status": "A"},
                {"path": "src dir/old.rs", "status": "D"},
            ])
        );
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: "),
            serde_json::json!({
                "workspace_id": "linked", "staged": false,
                "base": COMMIT_PARENT, "head": COMMIT_HEAD, "merge_base": false,
                "path": "src dir",
            })
        );
        assert!(prepared.task.contains("Focus: check auth"));
        assert!(prepared.task.contains("same diff_version until EOF"));
        assert!(prepared.task.contains("byte_offset=next_byte"));
        assert!(
            prepared
                .task
                .contains("same workspace_id, commit, and path")
        );
        assert!(
            prepared.task.contains(
                "For deleted files and parent context, set commit to the base value above"
            )
        );
        assert!(prepared.task.contains("commit=git.diff.base"));
        assert!(prepared.task.contains("commit=git.diff.head"));
        assert!(
            prepared
                .task
                .contains("call git.glob with the same workspace_id")
        );
        assert!(prepared.task.contains(
            "offset=next_offset and the same workspace_id, commit, and pattern until eof"
        ));
        assert!(
            prepared
                .task
                .contains("git.read_file with that same workspace_id and commit")
        );
        assert!(
            prepared
                .task
                .contains("Do not use workspace.glob to discover historical paths")
        );
        assert!(prepared.task.contains("binary or mode-only changes"));
        assert!(prepared.task.contains(
            "Do not use workspace.read, git.status, or live Workspace or index contents"
        ));
        assert!(!prepared.task.contains("release~1"));
        assert_eq!(prepared.task.matches(COMMIT_HEAD).count(), 1);
        assert_eq!(prepared.task.matches(COMMIT_PARENT).count(), 1);

        let file = prepare_review(&listing, Some("src dir/old.rs"), None).unwrap();
        assert_eq!(file.selected_paths, ["src dir/old.rs"]);
        assert_eq!(
            task_json(&file.task, "git.diff arguments: ")["path"],
            "src dir/old.rs"
        );
    }

    #[test]
    fn branch_task_pins_actual_baseline_and_head_for_both_comparison_modes() {
        for comparison in [ReviewComparisonMode::Exact, ReviewComparisonMode::MergeBase] {
            let mut listing = listing_with_statuses(
                ChangeScope::Branch {
                    head: "feature".to_owned(),
                    base: "origin/main".to_owned(),
                    comparison,
                },
                &[
                    ("src dir/new.rs", "A"),
                    ("src dir/deleted.rs", "D"),
                    ("other.rs", "M"),
                ],
            );
            listing.workspace_id = WorkspaceId::new("linked").unwrap();
            let prepared =
                prepare_review(&listing, Some("src dir///"), Some("check auth")).unwrap();
            let baseline = match comparison {
                ReviewComparisonMode::Exact => BRANCH_BASE,
                ReviewComparisonMode::MergeBase => COMMIT_PARENT,
            };
            let expected_target = match comparison {
                ReviewComparisonMode::Exact => format!(
                    "branch exact: base origin/main ({BRANCH_BASE}) -> head feature ({COMMIT_HEAD})"
                ),
                ReviewComparisonMode::MergeBase => format!(
                    "branch merge-base: base origin/main ({BRANCH_BASE}); baseline {COMMIT_PARENT} -> head feature ({COMMIT_HEAD})"
                ),
            };
            assert_eq!(prepared.scope, "branch");
            assert_eq!(prepared.target, expected_target);
            assert_eq!(prepared.target.matches(BRANCH_BASE).count(), 1);
            assert_eq!(prepared.resolved_base.as_deref(), Some(baseline));
            assert_eq!(prepared.resolved_head.as_deref(), Some(COMMIT_HEAD));
            assert_eq!(
                prepared.branch,
                Some(ReviewBranchTarget {
                    base_ref: "origin/main".to_owned(),
                    head_ref: "feature".to_owned(),
                    comparison,
                    base_ref_commit: BRANCH_BASE.to_owned(),
                })
            );
            assert_eq!(
                prepared.selected_paths,
                ["src dir/new.rs", "src dir/deleted.rs"]
            );
            assert_eq!(
                task_json(&prepared.task, "Selected files (JSON): "),
                serde_json::json!([
                    {"path": "src dir/new.rs", "status": "A"},
                    {"path": "src dir/deleted.rs", "status": "D"},
                ])
            );
            assert_eq!(
                task_json(&prepared.task, "git.diff arguments: "),
                serde_json::json!({
                    "workspace_id": "linked", "staged": false,
                    "base": baseline, "head": COMMIT_HEAD, "merge_base": false,
                    "path": "src dir",
                })
            );
            assert!(prepared.task.contains(&format!("Scope: {expected_target}")));
            assert!(prepared.task.contains("Focus: check auth"));
            assert!(
                prepared
                    .task
                    .contains("compare from the fixed baseline to the fixed target")
            );
            assert!(prepared.task.contains("same arguments and path with byte_offset=next_byte and the same diff_version until EOF"));
            assert!(prepared.task.contains("commit=git.diff.head"));
            assert!(
                prepared
                    .task
                    .contains("call git.glob with the same workspace_id")
            );
            assert!(prepared.task.contains(
                "offset=next_offset and the same workspace_id, commit, and pattern until eof"
            ));
            assert!(prepared.task.contains("For deleted files and baseline context, set commit to the actual comparison baseline above (commit=git.diff.base)"));
            assert!(
                prepared
                    .task
                    .contains("same workspace_id, commit, and path")
            );
            assert!(prepared.task.contains(
                "Do not use workspace.read, git.status, or live Workspace or index contents"
            ));
            assert!(prepared.task.contains("binary or mode-only changes"));
            if comparison == ReviewComparisonMode::MergeBase {
                assert!(
                    prepared
                        .task
                        .contains("The merge-base was resolved in preflight")
                );
                assert!(prepared.task.contains("do not recompute the merge-base"));
            }

            let full = prepare_review(&listing, None, None).unwrap();
            let full_diff = task_json(&full.task, "git.diff arguments: ");
            assert_eq!(full.selected_paths.len(), 3);
            assert!(full_diff.get("path").is_none());
            assert_eq!(full_diff["base"], baseline);
            assert_eq!(full_diff["head"], COMMIT_HEAD);
            assert_eq!(full_diff["merge_base"], false);

            let deleted = prepare_review(&listing, Some("src dir/deleted.rs"), None).unwrap();
            assert_eq!(deleted.selected_paths, ["src dir/deleted.rs"]);
            assert_eq!(
                task_json(&deleted.task, "git.diff arguments: ")["path"],
                "src dir/deleted.rs"
            );
        }
    }

    #[test]
    fn root_commit_task_compares_empty_tree_and_reads_context_at_head() {
        let mut listing = listing_with_statuses(
            ChangeScope::Commit("HEAD".to_owned()),
            &[("new\nfile.rs", "A"), ("image.bin", "A")],
        );
        listing.base_commit = None;
        let prepared = prepare_review(&listing, None, None).unwrap();
        assert_eq!(prepared.resolved_base, None);
        assert_eq!(prepared.resolved_head.as_deref(), Some(COMMIT_HEAD));
        assert_eq!(
            prepared.target,
            format!("commit {COMMIT_HEAD} (root; empty tree)")
        );
        assert_eq!(
            task_json(&prepared.task, "git.diff arguments: "),
            serde_json::json!({
                "workspace_id": "review-test-root", "staged": false,
                "empty_tree": true, "head": COMMIT_HEAD,
            })
        );
        assert_eq!(
            task_json(&prepared.task, "Selected files (JSON): "),
            serde_json::json!([
                {"path": "new\nfile.rs", "status": "A"},
                {"path": "image.bin", "status": "A"},
            ])
        );
        assert!(prepared.task.contains("root commit against the empty tree"));
        assert!(
            prepared
                .task
                .contains("Use git.diff with the arguments above")
        );
        assert!(
            prepared
                .task
                .contains("narrow path to an individual selected file")
        );
        assert!(prepared.task.contains("same diff_version until EOF"));
        assert!(prepared.task.contains("commit=git.diff.head"));
        assert!(
            prepared
                .task
                .contains("call git.glob with the same workspace_id")
        );
        assert!(!prepared.task.contains("commit=git.diff.base"));
        assert!(prepared.task.contains("binary or mode-only changes"));
        assert!(prepared.task.contains("byte_offset=next_byte"));
        assert!(prepared.task.contains(
            "Do not use workspace.read, git.status, or live Workspace or index contents"
        ));
        assert_eq!(prepared.task.matches(COMMIT_HEAD).count(), 1);

        let file = prepare_review(&listing, Some("new\nfile.rs"), None).unwrap();
        assert_eq!(file.selected_paths, ["new\nfile.rs"]);
        assert_eq!(
            task_json(&file.task, "git.diff arguments: "),
            serde_json::json!({
                "workspace_id": "review-test-root", "staged": false,
                "empty_tree": true, "head": COMMIT_HEAD, "path": "new\nfile.rs",
            })
        );
    }

    #[test]
    fn commit_task_reads_many_files_in_one_scope_by_default() {
        let paths = (0..12).map(|i| format!("src/{i}.rs")).collect::<Vec<_>>();
        let paths = paths.iter().map(String::as_str).collect::<Vec<_>>();
        let listing = listing(ChangeScope::Commit("HEAD".to_owned()), &paths);
        for path in [None, Some(".///")] {
            let prepared = prepare_review(&listing, path, None).unwrap();
            assert_eq!(prepared.selected_paths.len(), 12);
            let diff = task_json(&prepared.task, "git.diff arguments: ");
            assert_eq!(diff["base"], COMMIT_PARENT);
            assert_eq!(diff["head"], COMMIT_HEAD);
            assert!(diff.get("path").is_none());
            assert!(
                prepared
                    .task
                    .contains("Use git.diff with the arguments above")
            );
            assert!(
                !prepared
                    .task
                    .contains("For each selected path, call git.diff")
            );
            assert!(prepared.task.contains("same arguments and path"));
        }
    }

    #[test]
    fn task_size_limit_is_an_explicit_preflight_error() {
        let plain = listing(ChangeScope::Worktree, &["newXfile.rs"]);
        let short = prepare_review(&plain, None, Some("x")).unwrap();
        let focus_size = MAX_REVIEW_TASK_BYTES - short.task.len() + 1;
        let exact = "x".repeat(focus_size);
        assert_eq!(
            prepare_review(&plain, None, Some(&exact))
                .unwrap()
                .task
                .len(),
            MAX_REVIEW_TASK_BYTES
        );
        let over = "x".repeat(focus_size + 1);
        let error = prepare_review(&plain, None, Some(&over)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("maximum is 8192 bytes"));

        let escaped = listing(ChangeScope::Worktree, &["new\nfile.rs"]);
        let error = prepare_review(&escaped, None, Some(&exact)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    fn json_tool_result(value: serde_json::Value) -> ToolResult {
        ToolResult::json(
            value.to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
    }

    #[test]
    fn recheck_summary_and_export_note_show_omissions_and_ambiguity_once() {
        let model = "[F2 still present] billing.py:50 threshold is wrong\n\
                     [F3 unverified] inventory.py could not be read\n\
                     [F4 resolved] first claim\n[F4 still present] conflicting claim";
        let result = json_tool_result(serde_json::json!({
            "summary": model,
            "finding_recheck": {
                "original_ledger_index": 27,
                "original_count": 5,
                "reported": {"F2": "still present", "F3": "unverified", "F4": "ambiguous"}
            }
        }));
        let note = finding_recheck_note(&result).unwrap();
        assert_eq!(
            note,
            "Original review: ledger 27\n\nNot reported this round: F1, F5\n\nAmbiguous this round: F4"
        );
        assert!(!note.contains("F2"));
        assert!(!note.contains("F3"));
        assert_eq!(review_summary(Some(&result)), format!("{note}\n\n{model}"));
    }

    #[test]
    fn recheck_summary_leaves_reported_and_legacy_results_as_original_text() {
        let model = "[F2 unverified] missing file\n[F1 resolved] fixed";
        let complete = json_tool_result(serde_json::json!({
            "summary": model,
            "finding_recheck": {
                "original_ledger_index": 18,
                "original_count": 2,
                "reported": {"F1": "resolved", "F2": "unverified"}
            }
        }));
        assert_eq!(finding_recheck_note(&complete), None);
        assert_eq!(review_summary(Some(&complete)), model);

        for value in [
            serde_json::json!({"summary": "old unnumbered finding"}),
            serde_json::json!({"summary": "[F1] original finding", "finding_count": 1}),
            serde_json::json!({"summary": "review failed before completion"}),
        ] {
            let expected = value["summary"].as_str().unwrap().to_owned();
            let result = json_tool_result(value);
            assert_eq!(finding_recheck_note(&result), None);
            assert_eq!(review_summary(Some(&result)), expected);
        }
        let text = ToolResult::text(
            "Direct review child outcome is unknown",
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        assert_eq!(finding_recheck_note(&text), None);
        assert_eq!(review_summary(Some(&text)), text.content().as_str());
        assert_eq!(review_summary(None), "unavailable");
    }

    #[test]
    fn truncated_recheck_only_points_to_the_complete_child_session() {
        let model = "[F2 still present] evidence\n[Subtask summary truncated]";
        for reported in [None, Some(serde_json::json!({"F2": "ambiguous"}))] {
            let mut recheck = serde_json::json!({
                "original_ledger_index": 8,
                "original_count": 3,
                "truncated": true
            });
            if let Some(reported) = reported {
                recheck["reported"] = reported;
            }
            let result = json_tool_result(serde_json::json!({
                "summary": model,
                "finding_recheck": recheck
            }));
            let note = finding_recheck_note(&result).unwrap();
            assert_eq!(
                note,
                "Original review: ledger 8\n\nRecheck summary truncated; inspect the full child session to check the original findings."
            );
            assert_eq!(review_summary(Some(&result)), format!("{note}\n\n{model}"));
        }
    }

    #[test]
    fn invalid_or_unbounded_finding_metadata_keeps_the_original_summary() {
        for metadata in [
            serde_json::json!({"original_ledger_index": 1, "original_count": u64::MAX, "reported": {}}),
            serde_json::json!({"original_ledger_index": 1, "original_count": "2", "reported": {}}),
            serde_json::json!({"original_ledger_index": 1, "original_count": 2}),
            serde_json::json!({"original_ledger_index": "1", "original_count": 2, "reported": {}}),
            serde_json::json!({"original_ledger_index": 1, "original_count": 2, "reported": {"F1": null}}),
        ] {
            let result = json_tool_result(serde_json::json!({
                "summary": "original model text",
                "finding_recheck": metadata
            }));
            assert_eq!(finding_recheck_note(&result), None);
            assert_eq!(review_summary(Some(&result)), "original model text");
        }
        let bounded = json_tool_result(serde_json::json!({
            "summary": "model text",
            "finding_recheck": {
                "original_ledger_index": 0,
                "original_count": 1638,
                "reported": {}
            }
        }));
        let note = finding_recheck_note(&bounded).unwrap();
        assert!(note.contains("F1638"));
        assert!(note.len() < 16 * 1024);
    }

    #[test]
    fn missing_usage_is_displayed_as_unavailable() {
        let result = ToolResult::json(
            r#"{"model_requests":0,"usage":[]}"#.to_owned(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        assert_eq!(
            outcome_metrics(Some(&result)),
            ("0".to_owned(), "unavailable".to_owned())
        );
    }

    #[test]
    fn usage_metrics_sum_each_reported_observation_without_double_counting_totals() {
        let usage = (0..5)
            .map(|_| {
                serde_json::json!({
                    "source": "provider_reported",
                    "finality": "final",
                    "input_tokens": 12,
                    "output_tokens": 3,
                    "total_tokens": 15,
                })
            })
            .collect::<Vec<_>>();
        let result = ToolResult::json(
            serde_json::json!({"model_requests": 5, "usage": usage}).to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let (_, usage) = outcome_metrics(Some(&result));
        assert!(usage.contains("observations=5/5"), "{usage}");
        assert!(usage.contains("input 60"), "{usage}");
        assert!(usage.contains("output 15"), "{usage}");
        assert!(usage.contains("total 75"), "{usage}");
    }

    #[test]
    fn usage_metrics_separate_final_provisional_and_estimated_tokens_with_a_missing_request() {
        let result = json_tool_result(serde_json::json!({
            "model_requests": 4,
            "usage": [
                {"source": "provider_reported", "finality": "final",
                 "input_tokens": 4, "output_tokens": 2, "total_tokens": 6},
                {"source": "provider_reported", "finality": "provisional",
                 "input_tokens": 321, "output_tokens": 12, "total_tokens": 333},
                {"source": "local_estimate", "finality": "provisional", "input_tokens": 50}
            ]
        }));
        let (requests, usage) = outcome_metrics(Some(&result));
        assert_eq!(requests, "4");
        assert!(usage.contains("observations=3/4"), "{usage}");
        assert!(
            usage.contains("Provider (1 final) · input 4, output 2, total 6"),
            "{usage}"
        );
        assert!(
            usage.contains("Provider (1 provisional) · input 321, output 12, total 333"),
            "{usage}"
        );
        assert!(
            usage.ends_with("Local estimate (1 provisional) · input 50"),
            "{usage}"
        );
        assert!(!usage.contains("total 339"), "{usage}");
        assert!(!usage.contains("input 375"), "{usage}");
    }

    #[test]
    fn usage_metrics_marks_partial_and_provisional_observations_without_zero_fill() {
        let result = ToolResult::json(
            serde_json::json!({
                "model_requests": 3,
                "usage": [
                    {
                        "source": "provider_reported",
                        "finality": "final",
                        "input_tokens": 12,
                        "total_tokens": 15
                    },
                    {
                        "source": "provider_reported",
                        "finality": "provisional",
                        "input_tokens": 8,
                        "output_tokens": 2,
                        "total_tokens": 10
                    }
                ]
            })
            .to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let (_, usage) = outcome_metrics(Some(&result));
        assert!(usage.contains("observations=2/3"), "{usage}");
        assert!(
            usage.contains("Provider (1 final) · input 12, total 15"),
            "{usage}"
        );
        assert!(
            usage.contains("Provider (1 provisional) · input 8, output 2, total 10"),
            "{usage}"
        );
        assert!(!usage.contains("total 25"), "{usage}");
        assert!(!usage.contains("output 2 ("), "{usage}");
        assert!(!usage.contains("cache"), "{usage}");
        assert!(!usage.contains("reasoning"), "{usage}");

        let result = ToolResult::json(
            serde_json::json!({
                "usage": [{"input_tokens": 1}, {"input_tokens": 2}]
            })
            .to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let (_, usage) = outcome_metrics(Some(&result));
        assert!(usage.contains("observations=2/unknown"), "{usage}");
    }

    #[test]
    fn usage_metrics_measure_field_coverage_within_each_subtotal() {
        let result = json_tool_result(serde_json::json!({
            "model_requests": 4,
            "usage": [
                {"source": "provider_reported", "finality": "final", "input_tokens": 23,
                 "output_tokens": 8, "cached_input_tokens": 4, "reasoning_tokens": 3,
                 "total_tokens": 31},
                {"source": "provider_reported", "finality": "provisional",
                 "input_tokens": 8, "output_tokens": 2, "total_tokens": 10},
                {"source": "provider_reported", "finality": "final",
                 "cache_creation_input_tokens": 0, "input_tokens": 5, "total_tokens": 7},
                null
            ]
        }));
        let (_, usage) = outcome_metrics(Some(&result));
        assert!(usage.contains("observations=3/4"), "{usage}");
        assert!(usage.contains("Provider (2 final) · input 28"), "{usage}");
        for counter in [
            "output 8",
            "cache creation 0",
            "cache read 4",
            "reasoning 3",
        ] {
            assert!(
                usage.contains(&format!("{counter} (1/2 reported observations)")),
                "{usage}"
            );
        }
        assert!(usage.contains("total 38"), "{usage}");
        assert!(
            usage.contains("Provider (1 provisional) · input 8, output 2, total 10"),
            "{usage}"
        );
    }

    #[test]
    fn usage_metrics_report_cache_creation_and_read_with_partial_coverage() {
        let result = ToolResult::json(
            serde_json::json!({
                "model_requests": 3,
                "usage": [
                    {"source": "provider_reported", "finality": "final", "input_tokens": 23,
                     "cache_creation_input_tokens": 2, "cached_input_tokens": 4, "total_tokens": 31},
                    {"source": "provider_reported", "finality": "final", "input_tokens": 0,
                     "cache_creation_input_tokens": 0},
                    {"source": "provider_reported", "finality": "final", "cached_input_tokens": 3}
                ]
            })
            .to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let (_, usage) = outcome_metrics(Some(&result));
        assert!(
            usage.contains("cache creation 2 (2/3 reported observations)"),
            "{usage}"
        );
        assert!(
            usage.contains("cache read 7 (2/3 reported observations)"),
            "{usage}"
        );
        assert!(
            usage.contains("total 31 (1/3 reported observations)"),
            "{usage}"
        );
    }
}
