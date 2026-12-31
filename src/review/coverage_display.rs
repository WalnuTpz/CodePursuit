use codepursuit_protocol::{ToolResult, ToolResultContent, ToolResultSensitivity};
use serde::Deserialize;

#[derive(Deserialize)]
struct HistoricalFileCoverage {
    files: Vec<FileCoverage>,
    omitted_paths: u64,
    patches: Option<Vec<PatchCoverage>>,
    omitted_patches: Option<u64>,
}

#[derive(Deserialize)]
struct MutablePatchCoverage {
    patches: Vec<PatchCoverage>,
    omitted_patches: u64,
    staged_observed: Option<bool>,
    unstaged_observed: Option<bool>,
}

#[derive(Deserialize)]
struct WorkspaceFileCoverage {
    files: Vec<WorkspaceFile>,
    omitted_files: u64,
}

#[derive(Deserialize)]
struct WorkspaceFile {
    path: String,
    #[serde(flatten)]
    status: WorkspaceFileStatus,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkspaceFileStatus {
    NoRecord,
    Partial {
        read_version: String,
        read_bytes: u64,
        size_bytes: u64,
        read_ranges: Vec<(u64, u64)>,
    },
    Complete {
        read_version: String,
        read_bytes: u64,
        size_bytes: u64,
    },
}

#[derive(Deserialize)]
struct FileCoverage {
    path: String,
    selected: bool,
    head: Option<FileStatus>,
    base: Option<FileStatus>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FileStatus {
    NameOnly,
    Partial { read_bytes: u64, size_bytes: u64 },
    Complete { read_bytes: u64, size_bytes: u64 },
}

#[derive(Deserialize)]
struct PatchCoverage {
    path: Option<String>,
    diff_version: String,
    utf8_replacements: u64,
    staged: Option<bool>,
    #[serde(flatten)]
    status: PatchStatus,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PatchStatus {
    Partial {
        read_bytes: u64,
        size_bytes: u64,
        read_ranges: Vec<(u64, u64)>,
    },
    Complete {
        read_bytes: u64,
        size_bytes: u64,
    },
}

impl PatchCoverage {
    fn line(&self) -> String {
        let scope = match &self.path {
            Some(filter) => format!("path filter: {}", path(filter)),
            None => "full comparison".to_owned(),
        };
        let status = match &self.status {
            PatchStatus::Complete {
                read_bytes,
                size_bytes,
            } => format!("complete {read_bytes}/{size_bytes} bytes"),
            PatchStatus::Partial {
                read_bytes,
                size_bytes,
                read_ranges,
            } => partial_status(*read_bytes, *size_bytes, read_ranges),
        };
        let replacements = if self.utf8_replacements > 0 {
            format!(
                " · UTF-8 replacements in full patch: {}",
                self.utf8_replacements
            )
        } else {
            String::new()
        };
        let version = short_version(&self.diff_version);
        let plane = match self.staged {
            Some(true) => "staged · ",
            Some(false) => "unstaged · ",
            None => "",
        };
        format!("  {plane}{scope} · {status}{replacements} · version {version}")
    }
}

impl WorkspaceFile {
    fn line(&self) -> String {
        let status = match &self.status {
            WorkspaceFileStatus::NoRecord => "no successful content read recorded".to_owned(),
            WorkspaceFileStatus::Partial {
                read_version,
                read_bytes,
                size_bytes,
                read_ranges,
            } => format!(
                "{} · read version {}",
                partial_status(*read_bytes, *size_bytes, read_ranges),
                short_version(read_version)
            ),
            WorkspaceFileStatus::Complete {
                read_version,
                read_bytes,
                size_bytes,
            } => format!(
                "complete {read_bytes}/{size_bytes} bytes · read version {}",
                short_version(read_version)
            ),
        };
        format!("  {} · {status}", path(&self.path))
    }
}

fn short_version(version: &str) -> String {
    let mut chars = version.chars();
    let prefix = chars.by_ref().take(19).collect::<String>();
    let more = if chars.next().is_some() { "…" } else { "" };
    format!("{prefix}{more}")
}

fn partial_status(read_bytes: u64, size_bytes: u64, read_ranges: &[(u64, u64)]) -> String {
    let ranges = if read_ranges.is_empty() {
        "none".to_owned()
    } else {
        read_ranges
            .iter()
            .map(|(start, end)| format!("{start}..{end}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("partial {read_bytes}/{size_bytes} bytes · read ranges {ranges}")
}

// Debug string quoting keeps line breaks, terminal controls and Unicode formatting
// characters inside a single, recognizable path label.
pub(crate) fn path(path: &str) -> String {
    format!("{path:?}")
}

pub(crate) fn read_scope(
    primary: &codepursuit_protocol::WorkspaceId,
    selected: &codepursuit_protocol::WorkspaceId,
) -> String {
    let primary_name = crate::terminal_text::terminal_text(primary.as_str());
    if primary == selected {
        format!(
            "Review targets selected changes. Supporting reads may cover all of {primary_name}."
        )
    } else {
        format!(
            "Review targets selected changes. Supporting reads may cover all of {primary_name} and {}.",
            crate::terminal_text::terminal_text(selected.as_str())
        )
    }
}

pub(crate) fn selection(review: &crate::ReviewView) -> String {
    if crate::review::manifest::uses_manifest(&review.task) {
        format!(
            "{} selected (inspect --json for the full list)",
            review.selected_paths.len()
        )
    } else {
        review
            .selected_paths
            .iter()
            .map(|name| path(name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub(crate) fn review_lines(review: &crate::ReviewView) -> Option<Vec<String>> {
    let child = review.child_session_id.as_str();
    let mut lines = lines(
        review.result.as_ref(),
        review.resolved_base.is_some(),
        child,
    )?;
    if !crate::review::manifest::uses_manifest(&review.task) {
        return Some(lines);
    }
    let result = review.result.as_ref()?;
    let ToolResultContent::Json(content) = result.content() else {
        return Some(lines);
    };
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let Some(layers) = value["mutable_patch_coverage"].get("layers") else {
        return Some(lines);
    };
    let mut summary = vec!["Selected files by layer (successful reads):".to_owned()];
    let mut pending = false;
    for layer in ["staged", "unstaged", "untracked", "absent"] {
        let Some(states) = layers[layer].as_str() else {
            continue;
        };
        let mut details = Vec::new();
        let mut counts = Vec::new();
        for (symbol, label) in [
            ('U', "unread"),
            ('P', "partial"),
            ('S', "stale"),
            ('M', "missing on disk"),
            ('X', "unavailable for reading"),
            ('C', "complete"),
        ] {
            let matching = review
                .selected_paths
                .iter()
                .zip(states.chars())
                .filter_map(|(name, state)| (state == symbol).then_some(name))
                .collect::<Vec<_>>();
            if matching.is_empty() {
                continue;
            }
            counts.push(format!("{} {label}", matching.len()));
            pending |= matches!(symbol, 'U' | 'P' | 'S');
            let examples = matching
                .iter()
                .take(3)
                .map(|name| path(name))
                .collect::<Vec<_>>()
                .join(", ");
            let more = if matching.len() > 3 {
                format!(" and {} more", matching.len() - 3)
            } else {
                String::new()
            };
            details.push(format!("    {label} · {examples}{more}"));
        }
        if !counts.is_empty() {
            let layer = if layer == "absent" {
                "no longer in changes"
            } else {
                layer
            };
            summary.push(format!("  {layer} · {}", counts.join(" · ")));
            summary.extend(details);
        }
    }
    if let Some(n) = layers["invalidated"].as_u64().filter(|n| *n > 0) {
        summary.push(format!("  {n} earlier file versions became stale."));
    }
    if pending && value.get("recheck_file_coverage").is_some() {
        summary.push(format!(
            "Recheck again with fresh evidence: /review --recheck {}",
            crate::terminal_text::terminal_text(child)
        ));
    } else if pending {
        summary.push(format!(
            "Continue missing reads: /review --continue {} inspect remaining changes",
            crate::terminal_text::terminal_text(child)
        ));
    }
    summary.append(&mut lines);
    Some(summary)
}

pub(crate) fn lines(
    result: Option<&ToolResult>,
    has_base: bool,
    child: &str,
) -> Option<Vec<String>> {
    let result = result?;
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return None;
    }
    let ToolResultContent::Json(content) = result.content() else {
        return None;
    };
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let mut lines = Vec::new();
    if let Some(findings) = value["findings"].as_array() {
        let ids = findings
            .iter()
            .filter_map(|item| {
                Some(format!(
                    "F{} {}:{}",
                    item["number"].as_u64()?,
                    path(item["path"].as_str()?),
                    item["line"].as_u64()?
                ))
            })
            .collect::<Vec<_>>();
        lines.push(format!("Indexed defects: {}", ids.join(", ")));
    }
    if let Some(missing) = value["findings_without_evidence"].as_u64() {
        lines.push(format!(
            "Not indexed ({missing}): missing version evidence. Read each file’s complete patch in the selected scope. Staged reviews require staged=true."
        ));
    }
    if let Some(note) = value["finding_index_omitted"].as_str() {
        lines.push(crate::terminal_text::terminal_text(note).into_owned());
    }
    if value["unverified_fix"].as_bool() == Some(true) {
        lines.push("Fix unverified. A unique original finding and a complete read of the changed, current file are required. Verify staged changes separately.".to_owned());
    }
    let mut has_omissions = false;
    if let Some(coverage) = value.get("historical_file_coverage") {
        lines.push(
            "Historical file evidence through this turn (successful name matches and content reads):"
                .to_owned(),
        );
        match serde_json::from_value::<HistoricalFileCoverage>(coverage.clone()) {
            Ok(coverage) => {
                if coverage.files.is_empty() {
                    lines.push("  No file evidence listed.".to_owned());
                }
                for file in coverage.files {
                    let selection = if file.selected { "selected" } else { "context" };
                    lines.push(format!("  {selection}: {}", path(&file.path)));
                    let mut endpoints = format!("    head: {}", status(file.head.as_ref()));
                    if has_base {
                        endpoints.push_str(&format!(" · baseline: {}", status(file.base.as_ref())));
                    }
                    lines.push(endpoints);
                }
                if coverage.omitted_paths > 0 {
                    lines.push(format!("  Omitted paths: {}", coverage.omitted_paths));
                    has_omissions = true;
                }
                if let Some(patches) = coverage.patches {
                    lines.push(
                        "Historical patch evidence through this turn (unique bytes of displayed diff text):".to_owned(),
                    );
                    has_omissions |= append_patches(&mut lines, &patches, coverage.omitted_patches);
                }
            }
            Err(_) => lines.push("  File evidence unavailable: invalid result.".to_owned()),
        }
    } else {
        let coverage = value.get("mutable_patch_coverage")?;
        if value.get("recheck_file_coverage").is_none() {
            lines.push(format!(
                "Recheck fixes: /review --recheck {}",
                crate::terminal_text::terminal_text(child)
            ));
        }
        lines.push(
            "Git patch versions read during review, most recent first (unique bytes of displayed diff text):"
                .to_owned(),
        );
        match serde_json::from_value::<MutablePatchCoverage>(coverage.clone()) {
            Ok(coverage) => {
                has_omissions = if let (Some(staged), Some(unstaged)) =
                    (coverage.staged_observed, coverage.unstaged_observed)
                {
                    append_uncommitted_patches(
                        &mut lines,
                        &coverage.patches,
                        staged,
                        unstaged,
                        coverage.omitted_patches,
                    )
                } else {
                    append_patches(
                        &mut lines,
                        &coverage.patches,
                        Some(coverage.omitted_patches),
                    )
                };
            }
            Err(_) => lines.push("  Patch evidence unavailable: invalid result.".to_owned()),
        }
        if let Some(coverage) = value.get("untracked_file_coverage") {
            has_omissions |= append_workspace_files(
                &mut lines,
                coverage,
                "Files selected as untracked (source bytes read):",
                "untracked",
            );
        }
        if let Some(coverage) = value.get("selected_workspace_file_coverage") {
            has_omissions |= append_workspace_files(
                &mut lines,
                coverage,
                "Untracked files and paths no longer in changes (source bytes read):",
                "workspace",
            );
        }
        if let Some(coverage) = value.get("recheck_file_coverage") {
            has_omissions |= append_workspace_files(
                &mut lines,
                coverage,
                "Live Workspace files read during this recheck (source bytes):",
                "recheck",
            );
        }
    }
    if has_omissions {
        lines.push(format!(
            "  Inspect child: codepursuit inspect --config CONFIG --research {}",
            crate::terminal_text::terminal_text(child)
        ));
    }
    Some(lines)
}

fn append_uncommitted_patches(
    lines: &mut Vec<String>,
    patches: &[PatchCoverage],
    staged_observed: bool,
    unstaged_observed: bool,
    omitted_patches: u64,
) -> bool {
    lines.extend(patches.iter().map(PatchCoverage::line));
    for (staged, observed, label) in [
        (true, staged_observed, "staged"),
        (false, unstaged_observed, "unstaged"),
    ] {
        if !patches.iter().any(|patch| patch.staged == Some(staged)) {
            let evidence = if observed { "listed" } else { "recorded" };
            lines.push(format!("  {label} · no patch evidence {evidence}."));
        }
    }
    if omitted_patches > 0 {
        lines.push(format!("  Omitted patches: {omitted_patches}"));
        true
    } else {
        false
    }
}

fn append_workspace_files(
    lines: &mut Vec<String>,
    coverage: &serde_json::Value,
    title: &str,
    kind: &str,
) -> bool {
    lines.push(title.to_owned());
    match serde_json::from_value::<WorkspaceFileCoverage>(coverage.clone()) {
        Ok(coverage) => {
            lines.extend(coverage.files.iter().map(WorkspaceFile::line));
            if coverage.omitted_files > 0 {
                lines.push(format!(
                    "  Omitted {kind} file entries: {}",
                    coverage.omitted_files
                ));
                true
            } else {
                false
            }
        }
        Err(_) => {
            lines.push("  File evidence unavailable: invalid result.".to_owned());
            false
        }
    }
}

fn append_patches(
    lines: &mut Vec<String>,
    patches: &[PatchCoverage],
    omitted_patches: Option<u64>,
) -> bool {
    if patches.is_empty() {
        let empty = if omitted_patches == Some(0) {
            "  No patch evidence recorded."
        } else {
            "  No patch evidence listed."
        };
        lines.push(empty.to_owned());
    }
    lines.extend(patches.iter().map(PatchCoverage::line));
    if let Some(count) = omitted_patches.filter(|count| *count > 0) {
        lines.push(format!("  Omitted patches: {count}"));
        true
    } else {
        false
    }
}

fn status(status: Option<&FileStatus>) -> String {
    match status {
        Some(FileStatus::NameOnly) => "name only".to_owned(),
        Some(FileStatus::Partial {
            read_bytes,
            size_bytes,
        }) => format!("partial {read_bytes}/{size_bytes} unique bytes"),
        Some(FileStatus::Complete {
            read_bytes,
            size_bytes,
        }) => format!("complete {read_bytes}/{size_bytes} unique bytes"),
        None => "no record".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::ToolResultInjectionBoundary;
    use serde_json::{Value, json};

    fn result(content: Value) -> ToolResult {
        ToolResult::json(
            content.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
    }

    #[test]
    fn mutable_patch_evidence_displays_each_observed_version() {
        let path = "src/unsafe\n\u{1b}[31m\u{202e}.rs";
        let result = result(json!({
            "mutable_patch_coverage": {
                "patches": [
                    {"path": null, "diff_version": format!("sha256:{}", "a".repeat(64)),
                     "kind": "partial", "read_bytes": 50, "size_bytes": 100,
                     "read_ranges": [[20, 50], [80, 100]], "utf8_replacements": 2},
                    {"path": path, "diff_version": format!("sha256:{}", "b".repeat(64)),
                     "kind": "complete", "read_bytes": 45, "size_bytes": 45,
                     "utf8_replacements": 0},
                    {"path": path, "diff_version": format!("sha256:{}", "c".repeat(64)),
                     "kind": "partial", "read_bytes": 0, "size_bytes": 100,
                     "read_ranges": [], "utf8_replacements": 0}
                ],
                "omitted_patches": 3
            }
        }));
        let displayed = lines(Some(&result), false, "research-\u{1b}[31m").unwrap();
        assert_eq!(
            displayed,
            vec![
                "Recheck fixes: /review --recheck research-\\u{001B}[31m".to_owned(),
                "Git patch versions read during review, most recent first (unique bytes of displayed diff text):".to_owned(),
                "  full comparison · partial 50/100 bytes · read ranges 20..50, 80..100 · UTF-8 replacements in full patch: 2 · version sha256:aaaaaaaaaaaa…".to_owned(),
                format!("  path filter: {path:?} · complete 45/45 bytes · version sha256:bbbbbbbbbbbb…"),
                format!("  path filter: {path:?} · partial 0/100 bytes · read ranges none · version sha256:cccccccccccc…"),
                "  Omitted patches: 3".to_owned(),
                "  Inspect child: codepursuit inspect --config CONFIG --research research-\\u{001B}[31m".to_owned(),
            ]
        );
        assert!(displayed.iter().all(|line| !line.contains('\u{1b}')));
    }

    #[test]
    fn mutable_patch_evidence_distinguishes_empty_from_omitted() {
        let empty = result(json!({
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 0}
        }));
        let displayed = lines(Some(&empty), false, "child").unwrap();
        assert!(displayed.contains(&"  No patch evidence recorded.".to_owned()));
        assert!(!displayed.iter().any(|line| line.contains("Inspect child:")));

        let omitted = result(json!({
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 2}
        }));
        let displayed = lines(Some(&omitted), false, "child").unwrap();
        assert!(displayed.contains(&"  No patch evidence listed.".to_owned()));
        assert!(displayed.contains(&"  Omitted patches: 2".to_owned()));
        assert!(displayed.iter().any(|line| line.contains("Inspect child:")));
    }

    #[test]
    fn uncommitted_display_labels_same_path_on_both_planes() {
        let path = "same.rs";
        let result = result(json!({
            "mutable_patch_coverage": {
                "patches": [
                    {"path":path, "staged":true,
                     "diff_version":format!("sha256:{}", "a".repeat(64)),
                     "kind":"complete", "read_bytes":4, "size_bytes":4,
                     "utf8_replacements":0},
                    {"path":path, "staged":false,
                     "diff_version":format!("sha256:{}", "b".repeat(64)),
                     "kind":"partial", "read_bytes":2, "size_bytes":4,
                     "read_ranges":[[0,2]], "utf8_replacements":0}
                ],
                "omitted_patches":0, "staged_observed":true, "unstaged_observed":true
            }
        }));
        assert_eq!(
            lines(Some(&result), false, "child").unwrap(),
            vec![
                "Recheck fixes: /review --recheck child".to_owned(),
                "Git patch versions read during review, most recent first (unique bytes of displayed diff text):".to_owned(),
                "  staged · path filter: \"same.rs\" · complete 4/4 bytes · version sha256:aaaaaaaaaaaa…".to_owned(),
                "  unstaged · path filter: \"same.rs\" · partial 2/4 bytes · read ranges 0..2 · version sha256:bbbbbbbbbbbb…".to_owned(),
            ]
        );
    }

    #[test]
    fn uncommitted_display_distinguishes_unread_and_omitted_planes() {
        for staged in [true, false] {
            let unstaged = !staged;
            let one_plane = result(json!({
                "mutable_patch_coverage": {
                    "patches": [{"path":null, "staged":staged,
                        "diff_version":format!("sha256:{}", "a".repeat(64)),
                        "kind":"complete", "read_bytes":0, "size_bytes":0,
                        "utf8_replacements":0}],
                    "omitted_patches":0,
                    "staged_observed":staged, "unstaged_observed":unstaged
                }
            }));
            let displayed = lines(Some(&one_plane), false, "child").unwrap();
            let unread = if staged { "unstaged" } else { "staged" };
            assert!(displayed.contains(&format!("  {unread} · no patch evidence recorded.")));
            assert!(!displayed.iter().any(|line| line.contains("Inspect child:")));

            let result = result(json!({
                "mutable_patch_coverage": {
                    "patches": [], "omitted_patches":1,
                    "staged_observed":staged, "unstaged_observed":unstaged
                }
            }));
            let displayed = lines(Some(&result), false, "child").unwrap();
            let (read, unread) = if staged {
                ("staged", "unstaged")
            } else {
                ("unstaged", "staged")
            };
            assert!(displayed.contains(&format!("  {read} · no patch evidence listed.")));
            assert!(displayed.contains(&format!("  {unread} · no patch evidence recorded.")));
            assert!(displayed.contains(&"  Omitted patches: 1".to_owned()));
            assert!(displayed.iter().any(|line| line.contains("Inspect child:")));
        }

        let result = result(json!({
            "mutable_patch_coverage": {
                "patches": [{"path":"same.rs", "staged":false,
                    "diff_version":format!("sha256:{}", "b".repeat(64)),
                    "kind":"complete", "read_bytes":4, "size_bytes":4,
                    "utf8_replacements":0}],
                "omitted_patches":1, "staged_observed":true, "unstaged_observed":true
            }
        }));
        let displayed = lines(Some(&result), false, "child").unwrap();
        assert!(displayed.contains(&"  staged · no patch evidence listed.".to_owned()));
        assert!(
            !displayed
                .iter()
                .any(|line| line.contains("no patch evidence recorded"))
        );
        assert!(
            displayed
                .iter()
                .any(|line| line.contains("unstaged · path filter"))
        );
    }

    #[test]
    fn mutable_review_displays_patch_and_untracked_source_evidence_separately() {
        let path = "src/unsafe\n\u{1b}[31m\u{202e}.rs";
        let partial_version = format!("sha256:{}", "a".repeat(64));
        let complete_version = format!("sha256:{}", "b".repeat(64));
        let result = result(json!({
            "mutable_patch_coverage": {
                "patches": [{"path": path, "diff_version": format!("sha256:{}", "c".repeat(64)),
                    "kind": "complete", "read_bytes": 45, "size_bytes": 45,
                    "utf8_replacements": 0}],
                "omitted_patches": 1
            },
            "untracked_file_coverage": {
                "files": [
                    {"path": path, "kind": "partial", "read_version": partial_version,
                     "read_bytes": 8, "size_bytes": 20, "read_ranges": [[0, 4], [12, 16]]},
                    {"path": path, "kind": "complete", "read_version": complete_version,
                     "read_bytes": 5, "size_bytes": 5},
                    {"path": "unread.rs", "kind": "no_record"},
                    {"path": "empty-range.rs", "kind": "partial", "read_version": partial_version,
                     "read_bytes": 0, "size_bytes": 20, "read_ranges": []}
                ],
                "omitted_files": 2
            }
        }));
        let displayed = lines(Some(&result), false, "child").unwrap();
        assert_eq!(
            displayed,
            vec![
                "Recheck fixes: /review --recheck child".to_owned(),
                "Git patch versions read during review, most recent first (unique bytes of displayed diff text):".to_owned(),
                format!("  path filter: {path:?} · complete 45/45 bytes · version sha256:cccccccccccc…"),
                "  Omitted patches: 1".to_owned(),
                "Files selected as untracked (source bytes read):".to_owned(),
                format!("  {path:?} · partial 8/20 bytes · read ranges 0..4, 12..16 · read version sha256:aaaaaaaaaaaa…"),
                format!("  {path:?} · complete 5/5 bytes · read version sha256:bbbbbbbbbbbb…"),
                "  \"unread.rs\" · no successful content read recorded".to_owned(),
                "  \"empty-range.rs\" · partial 0/20 bytes · read ranges none · read version sha256:aaaaaaaaaaaa…".to_owned(),
                "  Omitted untracked file entries: 2".to_owned(),
                "  Inspect child: codepursuit inspect --config CONFIG --research child".to_owned(),
            ]
        );
        assert!(displayed.iter().all(|line| !line.contains('\u{1b}')));
    }

    #[test]
    fn omitted_untracked_evidence_shows_child_when_patches_are_not_omitted() {
        let listed = result(json!({
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 0},
            "untracked_file_coverage": {
                "files": [{"path": "unread.rs", "kind": "no_record"}], "omitted_files": 0
            }
        }));
        let displayed = lines(Some(&listed), false, "child").unwrap();
        assert!(!displayed.iter().any(|line| line.contains("Inspect child:")));

        let omitted = result(json!({
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 0},
            "untracked_file_coverage": {"files": [], "omitted_files": 2}
        }));
        let displayed = lines(Some(&omitted), false, "child").unwrap();
        assert!(displayed.contains(&"  Omitted untracked file entries: 2".to_owned()));
        assert_eq!(
            displayed
                .iter()
                .filter(|line| line.contains("Inspect child:"))
                .count(),
            1
        );
    }

    #[test]
    fn recheck_displays_this_turns_live_workspace_evidence_for_original_paths() {
        let child = format!("research-{}", "a".repeat(64));
        let path = "src/unsafe\n\u{1b}[31m.rs";
        let result = result(json!({
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 0},
            "recheck_file_coverage": {
                "files": [
                    {"path": path, "kind": "partial", "read_version": format!("sha256:{}", "a".repeat(64)),
                     "read_bytes": 8, "size_bytes": 20, "read_ranges": [[0, 4], [12, 16]]},
                    {"path": "tracked.rs", "kind": "complete", "read_version": format!("sha256:{}", "b".repeat(64)),
                     "read_bytes": 5, "size_bytes": 5},
                    {"path": "no-longer-in-diff.rs", "kind": "no_record"}
                ],
                "omitted_files": 2
            }
        }));
        let displayed = lines(Some(&result), false, &child).unwrap();
        assert_eq!(
            displayed,
            vec![
                "Git patch versions read during review, most recent first (unique bytes of displayed diff text):".to_owned(),
                "  No patch evidence recorded.".to_owned(),
                "Live Workspace files read during this recheck (source bytes):".to_owned(),
                format!("  {path:?} · partial 8/20 bytes · read ranges 0..4, 12..16 · read version sha256:aaaaaaaaaaaa…"),
                "  \"tracked.rs\" · complete 5/5 bytes · read version sha256:bbbbbbbbbbbb…".to_owned(),
                "  \"no-longer-in-diff.rs\" · no successful content read recorded".to_owned(),
                "  Omitted recheck file entries: 2".to_owned(),
                format!("  Inspect child: codepursuit inspect --config CONFIG --research {child}"),
            ]
        );
        assert!(displayed.iter().all(|line| !line.contains('\u{1b}')));
    }

    #[test]
    fn initial_local_result_has_a_full_recheck_command() {
        let child = format!("research-{}", "b".repeat(64));
        let result = result(json!({
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 0}
        }));
        let displayed = lines(Some(&result), false, &child).unwrap();
        assert_eq!(
            displayed[0],
            format!("Recheck fixes: /review --recheck {child}")
        );
        assert!(!displayed.iter().any(|line| line.contains("Inspect child:")));
    }
}
