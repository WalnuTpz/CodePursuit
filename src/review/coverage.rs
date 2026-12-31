pub(crate) mod manifest;
mod patch;
mod workspace;

use crate::tools::{
    GIT_DIFF_OPERATION, GIT_GLOB_OPERATION, GIT_READ_FILE_OPERATION, WORKSPACE_READ_OPERATION,
};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, ExecutionTransaction, SemanticLedgerEntry, ToolIntent,
    ToolPrincipalKind,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectOutcome, ReviewStartedPayload, ToolResultContent,
    ToolResultSensitivity,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

const MAX_COVERAGE_BYTES: usize = 12 * 1024;

pub(crate) struct ReviewCoverage {
    pub(crate) comparison: Value,
    pub(crate) files: Option<(&'static str, Value)>,
    read_versions: BTreeMap<String, String>,
    patch_versions: BTreeMap<String, patch::Version>,
}

impl ReviewCoverage {
    /// A later partial read must not fall back to an older complete version.
    pub(crate) fn read_version(&self, path: &str) -> Option<&str> {
        self.read_versions.get(path).map(String::as_str)
    }

    /// A patch token identifies a comparison, not the live file contents.
    pub(crate) fn patch_version(&self, path: &str) -> Option<&str> {
        match self.patch_versions.get(path)? {
            patch::Version::File(version) => Some(version),
            patch::Version::Aggregate(_) => None,
        }
    }

    /// The returned comparison contains this path. Its token belongs to the entire query.
    pub(crate) fn aggregate_version(&self, path: &str) -> Option<&str> {
        match self.patch_versions.get(path)? {
            patch::Version::Aggregate(version) => Some(version),
            patch::Version::File(_) => None,
        }
    }
}

/// Snapshot pages returned by this child. Parent snapshots may have omitted rows
/// or ranges. Rechecks measure the current invocation's selected live files.
pub(crate) fn review_coverage(
    review: &ReviewStartedPayload,
    records: &[ExecutionTransaction],
    untracked_paths: &[String],
    record_start: usize,
    recheck_paths: Option<&[String]>,
) -> ReviewCoverage {
    collect(
        review,
        records,
        untracked_paths,
        record_start,
        recheck_paths,
    )
    .into_coverage()
}

fn collect<'a>(
    review: &'a ReviewStartedPayload,
    records: &[ExecutionTransaction],
    untracked_paths: &[String],
    record_start: usize,
    recheck_paths: Option<&[String]>,
) -> Coverage<'a> {
    let mut coverage = Coverage::new(review, untracked_paths);
    let records = if let Some(paths) = recheck_paths {
        // These are live Workspace reads, including when the review targets the index.
        coverage.workspace_files = Some(("recheck_file_coverage", workspace::Files::new(paths)));
        &records[record_start..]
    } else {
        records
    };
    let mut intents = HashMap::new();
    for entry in records.iter().flat_map(|record| record.ledger()) {
        match entry {
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
                ..
            } => {
                intents.insert((attempt_id, tool_call_id), intent);
            }
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } => {
                if let Some(intent) = intents.remove(&(attempt_id, tool_call_id)) {
                    coverage.observe(intent, outcome);
                }
            }
            _ => {}
        }
    }
    coverage
}

#[cfg_attr(test, derive(Clone))]
#[derive(Default)]
struct FileCoverage {
    selected: bool,
    head: EndpointCoverage,
    base: EndpointCoverage,
}

#[cfg_attr(test, derive(Clone))]
#[derive(Default)]
struct EndpointCoverage {
    named: bool,
    read: Option<ReadCoverage>,
}

#[derive(Clone)]
struct ReadCoverage {
    size: u64,
    ranges: Vec<(u64, u64)>,
}

impl ReadCoverage {
    fn new(size: u64) -> Self {
        Self {
            size,
            ranges: Vec::new(),
        }
    }

    fn read(&mut self, start: u64, end: u64) {
        self.ranges.push((start, end));
    }

    fn complete(&self) -> bool {
        self.clone().merged().0 == self.size
    }

    fn merged(mut self) -> (u64, Vec<(u64, u64)>) {
        self.ranges.sort_unstable();
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (start, end) in self.ranges {
            if start == end {
                continue;
            }
            if let Some((_, previous_end)) = ranges.last_mut()
                && start <= *previous_end
            {
                *previous_end = (*previous_end).max(end);
                continue;
            }
            ranges.push((start, end));
        }
        let read_bytes = ranges.iter().map(|(start, end)| end - start).sum();
        (read_bytes, ranges)
    }
}

impl EndpointCoverage {
    fn read(&mut self, size: u64, start: u64, end: u64) {
        let read = self.read.get_or_insert_with(|| ReadCoverage::new(size));
        read.read(start, end);
    }

    fn status(mut self) -> Option<Value> {
        let Some(read) = self.read.take() else {
            return self.named.then(|| json!({"kind": "name_only"}));
        };
        let size = read.size;
        let (read_bytes, _) = read.merged();
        Some(json!({
            "kind": if read_bytes == size { "complete" } else { "partial" },
            "read_bytes": read_bytes,
            "size_bytes": size,
        }))
    }
}

#[cfg_attr(test, derive(Clone))]
struct Coverage<'a> {
    review: &'a ReviewStartedPayload,
    files: BTreeMap<String, FileCoverage>,
    patches: patch::Patches,
    workspace_files: Option<(&'static str, workspace::Files)>,
    tracked_files: workspace::Files,
}

impl<'a> Coverage<'a> {
    fn new(review: &'a ReviewStartedPayload, untracked_paths: &[String]) -> Self {
        let mut files = BTreeMap::<String, FileCoverage>::new();
        if review.resolved_head.is_some() {
            for path in &review.selected_paths {
                files.entry(path.clone()).or_default().selected = true;
            }
        }
        Self {
            review,
            files,
            patches: patch::Patches::default(),
            tracked_files: workspace::Files::default(),
            workspace_files: (review.resolved_head.is_none() && !untracked_paths.is_empty()).then(
                || {
                    (
                        "untracked_file_coverage",
                        workspace::Files::new(untracked_paths),
                    )
                },
            ),
        }
    }

    fn observe(&mut self, intent: &ToolIntent, outcome: &CanonicalToolOutcome) {
        if intent.principal().kind() != ToolPrincipalKind::Builtin
            || intent.principal().id() != BUILTIN_TOOL_PRINCIPAL_ID_V1
        {
            return;
        }
        let operation = intent.normalized_operation();
        if !matches!(
            operation,
            GIT_DIFF_OPERATION
                | GIT_GLOB_OPERATION
                | GIT_READ_FILE_OPERATION
                | WORKSPACE_READ_OPERATION
        ) {
            return;
        }
        // These builtins plan one effect; the committed result is the unmodified
        // tool output, not a Provider message or a display preview.
        let CanonicalToolOutcome::Effect(effect) = outcome else {
            return;
        };
        if effect.outcome != EffectOutcome::Applied {
            return;
        }
        let Some(result) = effect.result.as_ref() else {
            return;
        };
        // A Workspace result can be returned to the parent and exported;
        // sensitive result contents are kept out of those surfaces.
        if result.sensitivity() == ToolResultSensitivity::Sensitive {
            return;
        }
        let arguments: Value = serde_json::from_str(intent.normalized_arguments())
            .expect("builtin intent contains canonical JSON");
        let workspace = arguments["workspace_id"]
            .as_str()
            .expect("builtin intent binds a Workspace");
        if workspace != self.review.workspace_id.as_str() {
            return;
        }
        if operation == WORKSPACE_READ_OPERATION {
            if self.review.resolved_head.is_none()
                && result.sensitivity() == ToolResultSensitivity::Workspace
                && arguments["metadata_only"].as_bool() != Some(true)
                && let ToolResultContent::Text(text) = result.content()
                && let Some(path) = arguments["path"].as_str()
            {
                // Initial reviews display only untracked bodies. Keep selected
                // tracked reads available for findings without adding display rows.
                let files = match &mut self.workspace_files {
                    Some((_, files)) if files.contains(path) => files,
                    _ if self
                        .review
                        .selected_paths
                        .iter()
                        .any(|selected| selected == path) =>
                    {
                        &mut self.tracked_files
                    }
                    _ => return,
                };
                files.observe(workspace, path, text);
            }
            return;
        }
        if operation == GIT_DIFF_OPERATION {
            if let ToolResultContent::Text(text) = result.content() {
                self.patches.observe(self.review, &arguments, text);
            }
            return;
        }
        if self.review.resolved_head.is_none() {
            return;
        }
        let commit = arguments["commit"]
            .as_str()
            .expect("historical builtin intent binds a commit");
        let at_head = self.review.resolved_head.as_deref() == Some(commit);
        let at_base = self.review.resolved_base.as_deref() == Some(commit);
        if !at_head && !at_base {
            return;
        }
        match (operation, result.content()) {
            (GIT_GLOB_OPERATION, ToolResultContent::Json(text)) => {
                let page: Value = serde_json::from_str(text).expect("ToolResult JSON is valid");
                let paths = page["paths"]
                    .as_array()
                    .expect("successful git.glob returns paths");
                for path in paths {
                    let path = path.as_str().expect("git.glob paths are strings");
                    let file = self.files.entry(path.to_owned()).or_default();
                    if at_head {
                        file.head.named = true;
                    }
                    if at_base {
                        file.base.named = true;
                    }
                }
            }
            (GIT_READ_FILE_OPERATION, ToolResultContent::Text(text)) => {
                let path = arguments["path"]
                    .as_str()
                    .expect("git.read_file intent binds a path");
                let offset = arguments["byte_offset"]
                    .as_u64()
                    .expect("git.read_file intent binds a byte offset");
                let Some((size, returned)) = read_page(text) else {
                    return;
                };
                let end = offset + returned;
                let file = self.files.entry(path.to_owned()).or_default();
                if at_head {
                    file.head.read(size, offset, end);
                }
                if at_base {
                    file.base.read(size, offset, end);
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    fn into_json(self) -> Value {
        self.into_coverage().comparison
    }

    fn into_coverage(self) -> ReviewCoverage {
        let versions = if self.review.resolved_head.is_none() {
            self.patches.complete_versions(&self.review.selected_paths)
        } else {
            BTreeMap::new()
        };
        self.into_coverage_with_layers(None, versions)
    }

    fn into_coverage_with_layers(
        self,
        layers: Option<Value>,
        patch_versions: BTreeMap<String, patch::Version>,
    ) -> ReviewCoverage {
        if self.review.resolved_head.is_none() {
            // Establish evidence before the shared display budget omits rows.
            let read_versions = self
                .workspace_files
                .iter()
                .map(|(_, files)| files)
                .chain(std::iter::once(&self.tracked_files))
                .flat_map(workspace::Files::complete_versions)
                .collect();
            let mut omitted_patches = self.patches.len();
            let mut patches = Vec::new();
            let mut comparison = json!({
                "patches": [], "omitted_patches": omitted_patches,
            });
            if let Some(layers) = layers {
                comparison["layers"] = layers;
            }
            if self.review.scope == "uncommitted" {
                comparison["staged_observed"] = json!(self.patches.observed(true));
                comparison["unstaged_observed"] = json!(self.patches.observed(false));
            }
            if let Some((key, files)) = self.workspace_files {
                let mut omitted_files = files.len();
                let mut workspace_files = Vec::new();
                // Count both fields as they appear together in the parent result.
                let mut bytes = serde_json::to_vec(&json!({
                    "mutable_patch_coverage": &comparison,
                    (key): {
                        "files": [], "omitted_files": omitted_files,
                    },
                }))
                .expect("coverage wrappers serialize")
                .len();
                include_interleaved(
                    self.patches.into_recent_rows(),
                    (&mut patches, &mut omitted_patches),
                    files.into_rows(),
                    (&mut workspace_files, &mut omitted_files),
                    &mut bytes,
                );
                comparison["patches"] = json!(patches);
                comparison["omitted_patches"] = json!(omitted_patches);
                return ReviewCoverage {
                    comparison,
                    read_versions,
                    patch_versions,
                    files: Some((
                        key,
                        json!({"files": workspace_files, "omitted_files": omitted_files}),
                    )),
                };
            }
            let mut bytes = serde_json::to_vec(&comparison)
                .expect("coverage wrapper serializes")
                .len();
            for row in self.patches.into_recent_rows() {
                include_row(row, &mut patches, &mut omitted_patches, &mut bytes);
            }
            comparison["patches"] = json!(patches);
            comparison["omitted_patches"] = json!(omitted_patches);
            return ReviewCoverage {
                comparison,
                read_versions,
                patch_versions,
                files: None,
            };
        }
        let mut selected = Vec::new();
        let mut supporting = Vec::new();
        for (path, file) in self.files {
            let mut row = json!({"path": path, "selected": file.selected});
            if let Some(status) = file.head.status() {
                row["head"] = status;
            }
            if let Some(status) = file.base.status() {
                row["base"] = status;
            }
            if file.selected {
                selected.push(row);
            } else {
                supporting.push(row);
            }
        }
        let mut omitted_paths = selected.len() + supporting.len();
        let mut omitted_patches = self.patches.len();
        let mut files = Vec::new();
        let mut patches = Vec::new();
        let mut bytes = serde_json::to_vec(&json!({
            "files": [], "omitted_paths": omitted_paths,
            "patches": [], "omitted_patches": omitted_patches,
        }))
        .expect("coverage wrapper serializes")
        .len();
        include_interleaved(
            self.patches.into_rows(),
            (&mut patches, &mut omitted_patches),
            selected.into_iter().chain(supporting),
            (&mut files, &mut omitted_paths),
            &mut bytes,
        );
        ReviewCoverage {
            read_versions: BTreeMap::new(),
            patch_versions: BTreeMap::new(),
            comparison: json!({
                "files": files, "omitted_paths": omitted_paths,
                "patches": patches, "omitted_patches": omitted_patches,
            }),
            files: None,
        }
    }
}

fn include_interleaved(
    mut first: impl Iterator<Item = Value>,
    (first_rows, first_omitted): (&mut Vec<Value>, &mut usize),
    mut second: impl Iterator<Item = Value>,
    (second_rows, second_omitted): (&mut Vec<Value>, &mut usize),
    bytes: &mut usize,
) {
    loop {
        let first_row = first.next();
        let second_row = second.next();
        if first_row.is_none() && second_row.is_none() {
            break;
        }
        if let Some(row) = first_row {
            include_row(row, first_rows, first_omitted, bytes);
        }
        if let Some(row) = second_row {
            include_row(row, second_rows, second_omitted, bytes);
        }
    }
}

fn include_row(row: Value, rows: &mut Vec<Value>, omitted: &mut usize, bytes: &mut usize) {
    let row_bytes = serde_json::to_vec(&row)
        .expect("coverage row serializes")
        .len();
    let candidate = *bytes + row_bytes + usize::from(!rows.is_empty()) - omitted.to_string().len()
        + (*omitted - 1).to_string().len();
    if candidate <= MAX_COVERAGE_BYTES {
        *bytes = candidate;
        *omitted -= 1;
        rows.push(row);
    }
}

fn read_page(text: &str) -> Option<(u64, u64)> {
    // Only the first blank-line-delimited header is metadata. The file body is
    // arbitrary text, including strings that look like additional headers.
    let (header, _) = text.split_once("\n\n")?;
    let field = |name: &str| {
        header
            .lines()
            .find_map(|line| line.strip_prefix(name))?
            .parse::<u64>()
            .ok()
    };
    Some((field("size_bytes: ")?, field("returned_bytes: ")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{EffectRecovery, PlannedEffect, ToolPrincipal, ToolProposal};
    use codepursuit_protocol::{
        CommandId, EffectId, EffectToolOutcome, ModelAttemptId, Revision, SessionId, ToolCallId,
        ToolResult, ToolResultInjectionBoundary, TurnId, WorkspaceId,
    };

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const OTHER: &str = "3333333333333333333333333333333333333333";
    const ROOT: &str = "linked\nroot";
    const LIVE_PATCH: &str = "diff --git a/a b/a\nindex 1234567..abcdef0 100644\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n";
    const VERSION_A: &str = concat!(
        "sha256:",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    const VERSION_B: &str = concat!(
        "sha256:",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    const VERSION_C: &str = concat!(
        "sha256:",
        "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
    );
    const VERSION_D: &str = concat!(
        "sha256:",
        "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
    );

    fn review(paths: &[&str]) -> ReviewStartedPayload {
        ReviewStartedPayload {
            turn_id: TurnId::new("parent-turn").unwrap(),
            workspace_id: WorkspaceId::new(ROOT).unwrap(),
            target: "branch".to_owned(),
            task: "review".to_owned(),
            scope: "branch".to_owned(),
            resolved_base: Some(BASE.to_owned()),
            resolved_head: Some(HEAD.to_owned()),
            branch: None,
            selected_paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            child_session_id: SessionId::new("review-child").unwrap(),
            provider: "fixture".to_owned(),
            model: "fixture".to_owned(),
        }
    }

    fn intent(
        operation: &str,
        arguments: Value,
        kind: ToolPrincipalKind,
        principal: &str,
    ) -> ToolIntent {
        ToolIntent::new(
            ToolCallId::new("call").unwrap(),
            ToolPrincipal::new(kind, principal, WorkspaceId::new("primary").unwrap()).unwrap(),
            operation,
            arguments.to_string(),
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(
                EffectId::new("effect").unwrap(),
                EffectRecovery::SafeRetry,
            )],
        )
        .unwrap()
    }

    fn builtin(operation: &str, arguments: Value) -> ToolIntent {
        intent(
            operation,
            arguments,
            ToolPrincipalKind::Builtin,
            BUILTIN_TOOL_PRINCIPAL_ID_V1,
        )
    }

    fn outcome(outcome: EffectOutcome, result: Option<ToolResult>) -> CanonicalToolOutcome {
        CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: EffectId::new("effect").unwrap(),
            outcome,
            result,
        })
    }

    fn read_intent(root: &str, commit: &str, path: &str, offset: u64) -> ToolIntent {
        builtin(
            GIT_READ_FILE_OPERATION,
            json!({
                "schema_version": 1, "workspace_id": root, "commit": commit,
                "path": path, "byte_offset": offset, "byte_count": 48,
            }),
        )
    }

    fn read_result(
        root: &str,
        commit: &str,
        path: &str,
        offset: u64,
        size: u64,
        body: &str,
    ) -> ToolResult {
        let end = offset + body.len() as u64;
        let continuation = if end == size {
            "eof: true".to_owned()
        } else {
            format!("next_byte: {end}")
        };
        // These two identifiers contain control characters and use the builtin's
        // escaped Path Debug format in the production result header.
        let root = if root.chars().any(char::is_control) {
            format!("{root:?}")
        } else {
            root.to_owned()
        };
        let path = if path.chars().any(char::is_control) {
            format!("{path:?}")
        } else {
            path.to_owned()
        };
        ToolResult::text(
            format!("workspace_id: {root}\ncommit: {commit}\npath: {path}\nblob: {HEAD}\nbyte_offset: {offset}\nreturned_bytes: {}\nsize_bytes: {size}\n{continuation}\n\n{body}", body.len()),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        ).unwrap()
    }

    fn diff_arguments(
        root: &str,
        path: Option<&str>,
        offset: u64,
        version: &str,
        merge: bool,
    ) -> Value {
        let mut arguments = json!({
            "schema_version": 1, "workspace_id": root, "staged": false,
            "base": "refs/heads/main", "head": "topic", "path": path,
            "byte_offset": offset, "byte_count": 4,
        });
        if merge {
            arguments["merge_base"] = json!(true);
        }
        if offset > 0 {
            arguments["diff_version"] = json!(version);
        }
        arguments
    }

    fn diff_result(
        root: &str,
        endpoints: (&str, &str, &str),
        version: &str,
        offset: u64,
        size: u64,
        body: &str,
        replacements: u64,
    ) -> ToolResult {
        let (baseline, head, comparison) = endpoints;
        let merge_base = if comparison == "merge_base" {
            format!("base_ref_commit: {OTHER}\n")
        } else {
            String::new()
        };
        let details =
            format!("baseline: {baseline}\nhead: {head}\ncomparison: {comparison}\n{merge_base}");
        diff_page_result(root, &details, version, offset, size, body, replacements)
    }

    fn diff_page_result(
        root: &str,
        details: &str,
        version: &str,
        offset: u64,
        size: u64,
        body: &str,
        replacements: u64,
    ) -> ToolResult {
        let end = offset + body.len() as u64;
        let continuation = if end == size {
            "eof: true".to_owned()
        } else {
            format!("next_byte: {end}")
        };
        let omitted = size - body.len() as u64;
        ToolResult::text(
            format!("workspace_id: {root}\n{details}operation: git.diff\noperation_access: read_only\ntermination: exited\nexit_code: Some(0)\nstdout_capture_end: eof\nstderr_capture_end: eof\nstdout_truncated: {}\nstdout_omitted_bytes: {omitted}\nstderr_truncated: false\nstderr_omitted_bytes: 0\ndiff_version: {version}\nbyte_offset: {offset}\nreturned_bytes: {}\nsize_bytes: {size}\nutf8_replacements: {replacements}\n{continuation}\n\nstdout:\n{body}\n\nstderr:\n", omitted != 0, body.len()),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        ).unwrap()
    }

    fn live_review(scope: &str) -> ReviewStartedPayload {
        let mut review = review(&["selected"]);
        review.scope = scope.to_owned();
        review.target = match scope {
            "worktree" => "worktree (unstaged + untracked)".to_owned(),
            "staged" => "staged".to_owned(),
            "uncommitted" => "uncommitted (staged + unstaged + untracked)".to_owned(),
            "base" => format!("base {BASE} (tracked worktree + untracked)"),
            _ => unreachable!(),
        };
        review.resolved_head = None;
        review.resolved_base = (scope == "base").then(|| BASE.to_owned());
        review
    }

    fn live_diff_arguments(
        root: &str,
        staged: bool,
        base: Option<&str>,
        path: Option<&str>,
        offset: u64,
        version: &str,
    ) -> Value {
        let mut arguments = json!({
            "schema_version": 1, "workspace_id": root, "staged": staged, "path": path,
            "byte_count": 4,
        });
        if let Some(base) = base {
            arguments["base"] = json!(base);
        }
        if offset > 0 {
            arguments["byte_offset"] = json!(offset);
            arguments["diff_version"] = json!(version);
        }
        arguments
    }

    fn live_diff_result(
        root: &str,
        base: Option<&str>,
        version: &str,
        offset: u64,
        size: u64,
        body: &str,
    ) -> ToolResult {
        let baseline = base.map_or_else(String::new, |base| {
            format!(
                "baseline: {base}\nbaseline_scope: resolved commit against current tracked worktree\n"
            )
        });
        diff_page_result(root, &baseline, version, offset, size, body, 0)
    }

    fn record_diff(coverage: &mut Coverage<'_>, arguments: Value, result: ToolResult) {
        coverage.observe(
            &builtin(GIT_DIFF_OPERATION, arguments),
            &outcome(EffectOutcome::Applied, Some(result)),
        );
    }

    fn record_read(
        coverage: &mut Coverage<'_>,
        path: &str,
        commit: &str,
        offset: u64,
        size: u64,
        body: &str,
    ) {
        coverage.observe(
            &read_intent(ROOT, commit, path, offset),
            &outcome(
                EffectOutcome::Applied,
                Some(read_result(ROOT, commit, path, offset, size, body)),
            ),
        );
    }

    fn workspace_arguments(root: &str, path: &str, byte_offset: Option<u64>) -> Value {
        let mut arguments = json!({
            "schema_version": 1, "workspace_id": root, "path": path,
        });
        if let Some(offset) = byte_offset {
            arguments["byte_offset"] = json!(offset);
            arguments["byte_count"] = json!(48);
            if offset > 0 {
                arguments["read_version"] = json!(VERSION_A);
            }
        } else {
            arguments["line_start"] = json!(1);
            arguments["line_count"] = json!(1);
        }
        arguments
    }

    fn workspace_result(
        root: &str,
        path: &str,
        version: &str,
        range: (u64, u64, u64),
        line_mode: bool,
        body: &str,
    ) -> ToolResult {
        let (offset, returned, size) = range;
        let mode = if line_mode {
            "line_start: 1\nreturned_lines: 1\nfinal_line_truncated: false\n"
        } else {
            ""
        };
        let continuation = if offset + returned == size {
            "eof: true".to_owned()
        } else if line_mode {
            "next_line: 2".to_owned()
        } else {
            format!("next_byte: {}", offset + returned)
        };
        ToolResult::text(
            format!(
                "workspace_id: {root}\npath: {path}\nread_version: {version}\n{mode}byte_offset: {offset}\nreturned_bytes: {returned}\nsize_bytes: {size}\n{continuation}\n\n{body}"
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
    }

    fn record_workspace_read(coverage: &mut Coverage<'_>, arguments: Value, result: ToolResult) {
        coverage.observe(
            &builtin(WORKSPACE_READ_OPERATION, arguments),
            &outcome(EffectOutcome::Applied, Some(result)),
        );
    }

    fn record_glob(coverage: &mut Coverage<'_>, commit: &str, paths: &[&str]) {
        let arguments = json!({"schema_version":1,"workspace_id":ROOT,"commit":commit,"pattern":"**/*","offset":0,"limit":100});
        let page = json!({"schema_version":1,"workspace_id":ROOT,"commit":commit,"pattern":"**/*","paths":paths,"eof":true});
        let result = ToolResult::json(
            page.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        coverage.observe(
            &builtin(GIT_GLOB_OPERATION, arguments),
            &outcome(EffectOutcome::Applied, Some(result)),
        );
    }

    fn file<'a>(coverage: &'a Value, path: &str) -> &'a Value {
        coverage["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == path)
            .unwrap()
    }

    fn patch<'a>(coverage: &'a Value, path: Option<&str>, version: &str) -> &'a Value {
        coverage["patches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|patch| patch["path"].as_str() == path && patch["diff_version"] == version)
            .unwrap()
    }

    fn append_call(
        records: &mut Vec<ExecutionTransaction>,
        turn: &str,
        operation: &str,
        arguments: Value,
        result: ToolResult,
    ) {
        let index = records.len();
        let turn_id = TurnId::new(turn).unwrap();
        let attempt_id = ModelAttemptId::new(format!("{turn}-{index}")).unwrap();
        let intent = builtin(operation, arguments);
        let tool_call_id = intent.tool_call_id().clone();
        let proposal = ToolProposal::new(
            tool_call_id.clone(),
            operation,
            intent.normalized_arguments(),
        )
        .unwrap();
        let intent_digest = intent.digest().clone();
        let entries = [
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal,
                intent,
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome: outcome(EffectOutcome::Applied, Some(result)),
            },
        ];
        for entry in entries {
            let index = records.len() as u64;
            records.push(ExecutionTransaction::new(
                CommandId::new(format!("{turn}-record-{index}")).unwrap(),
                Revision(index),
                Revision(index + 1),
                Vec::new(),
                vec![entry],
            ));
        }
    }

    #[test]
    fn tracked_finding_uses_the_latest_complete_body_without_adding_display_rows() {
        let review = live_review("worktree");
        let mut coverage = Coverage::new(&review, &[]);
        record_workspace_read(
            &mut coverage,
            workspace_arguments(ROOT, "support", Some(0)),
            workspace_result(ROOT, "support", VERSION_C, (0, 4, 4), false, "data"),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(ROOT, "selected", None),
            workspace_result(ROOT, "selected", VERSION_A, (0, 4, 8), true, "1: one\n"),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(ROOT, "selected", Some(4)),
            workspace_result(ROOT, "selected", VERSION_A, (4, 4, 8), false, "two\n"),
        );
        let result = coverage.clone().into_coverage();
        assert_eq!(result.read_version("selected"), Some(VERSION_A));
        assert_eq!(result.read_version("support"), None);
        assert!(result.files.is_none());
        assert_eq!(result.comparison, json!({"patches":[],"omitted_patches":0}));

        record_workspace_read(
            &mut coverage,
            workspace_arguments(ROOT, "selected", Some(0)),
            workspace_result(ROOT, "selected", VERSION_B, (0, 4, 8), false, "new\n"),
        );
        assert_eq!(coverage.into_coverage().read_version("selected"), None);
    }

    #[test]
    fn finding_patch_requires_the_exact_selected_file_and_complete_nonempty_version() {
        let mut review = live_review("staged");
        review.selected_paths = vec!["src/a".to_owned()];
        let mut coverage = Coverage::new(&review, &[]);
        for path in [None, Some("src")] {
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, true, None, path, 0, VERSION_A),
                live_diff_result(ROOT, None, VERSION_A, 0, 4, "diff"),
            );
        }
        let result = coverage.clone().into_coverage();
        assert_eq!(result.patch_version("src/a"), None);
        assert_eq!(result.patch_version("src"), None);
        let header = "diff --git a/src/a b/src/a\n";
        let bytes = header.len() as u64;
        for (version, offset, size, body, expected) in [
            (VERSION_B, 0, bytes, &header[..4], None),
            (VERSION_B, 4, bytes, &header[4..], Some(VERSION_B)),
            (VERSION_C, 0, bytes, &header[..4], None),
            (VERSION_D, 0, 0, "", None),
        ] {
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, true, None, Some("src/a"), offset, version),
                live_diff_result(ROOT, None, version, offset, size, body),
            );
            assert_eq!(
                coverage.clone().into_coverage().patch_version("src/a"),
                expected
            );
        }
    }

    #[test]
    fn staged_findings_require_complete_index_evidence() {
        let review = live_review("staged");
        let mut coverage = Coverage::new(&review, &[]);
        let title = "[F1] [P1] selected:1 Zero units refund 250";
        let index = |c: &Coverage<'_>| {
            crate::review::findings::index(title, &review, Some(&c.clone().into_coverage()))
                .unwrap()
        };
        record_workspace_read(
            &mut coverage,
            workspace_arguments(ROOT, "selected", Some(0)),
            workspace_result(ROOT, "selected", VERSION_A, (0, 4, 4), false, "one\n"),
        );
        let header = "diff --git a/selected b/selected\n";
        let size = header.len() as u64;
        let notice = "* Unmerged path selected\n";
        for (staged, version, size, body) in [
            (false, VERSION_B, size, header),
            (true, VERSION_C, size, &header[..4]),
            (true, VERSION_A, notice.len() as u64, notice),
        ] {
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, staged, None, Some("selected"), 0, version),
                live_diff_result(ROOT, None, version, 0, size, body),
            );
            let (items, missing) = index(&coverage);
            assert!(items.is_empty());
            assert_eq!(missing, 1);
        }
        record_diff(
            &mut coverage,
            live_diff_arguments(ROOT, true, None, Some("selected"), 0, VERSION_D),
            live_diff_result(ROOT, None, VERSION_D, 0, size, header),
        );
        let (items, missing) = index(&coverage);
        assert_eq!(items.len(), 1);
        assert_eq!(missing, 0);
        let payload = json!(&items[0]);
        assert_eq!(payload["diff_version"], VERSION_D);
        assert!(payload.get("read_version").is_none());
    }

    #[test]
    fn aggregate_finding_uses_only_headers_from_complete_selected_patch_pages() {
        let mut review = live_review("base");
        let ledger = "stock/ledger.py";
        let report = "stock/report.py";
        let missing = "stock/missing.py";
        review.selected_paths = [ledger, report, missing].map(str::to_owned).to_vec();
        let body = concat!(
            "diff --git a/stock/ledger.py b/stock/ledger.py\n",
            "@@ -1 +1 @@\n-old\n+diff --git a/stock/missing.py b/stock/missing.py\n",
            "diff --git a/stock/report.py b/stock/report.py\n",
            "@@ -1 +1 @@\n-end\n+end inclusive\n",
            "diff --git a/other.py b/other.py\n"
        );
        let size = body.len() as u64;
        let split = body.find("+diff").unwrap() + 1;
        let next = body.find("stock/report").unwrap() + 3;
        for path in [Some("stock"), None] {
            let mut coverage = Coverage::new(&review, &[]);
            for (start, end) in [(split, next), (0, split), (next - 2, body.len())] {
                let offset = start as u64;
                record_diff(
                    &mut coverage,
                    live_diff_arguments(ROOT, false, Some(BASE), path, offset, VERSION_A),
                    live_diff_result(ROOT, Some(BASE), VERSION_A, offset, size, &body[start..end]),
                );
                let result = coverage.clone().into_coverage();
                for file in [ledger, report] {
                    assert_eq!(
                        result.aggregate_version(file),
                        (end == body.len()).then_some(VERSION_A)
                    );
                    assert_eq!(result.patch_version(file), None);
                    assert_eq!(result.read_version(file), None);
                }
                for file in [missing, "other.py", "stock"] {
                    assert_eq!(result.aggregate_version(file), None);
                }
            }
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, false, Some(BASE), Some(ledger), 0, VERSION_B),
                live_diff_result(ROOT, Some(BASE), VERSION_B, 0, size, "diff"),
            );
            let result = coverage.into_coverage();
            assert_eq!(result.aggregate_version(ledger), None);
            assert_eq!(result.aggregate_version(report), Some(VERSION_A));
        }
    }

    #[test]
    fn aggregate_finding_for_a_file_replaced_by_a_directory() {
        // git diff --no-renames --cached -- x returns both the deletion and the addition.
        let body = concat!(
            "diff --git a/x b/x\ndeleted file mode 100644\nindex 90be1f3..0000000\n",
            "--- a/x\n+++ /dev/null\n@@ -1 +0,0 @@\n-before\n",
            "diff --git a/x/a b/x/a\nnew file mode 100644\nindex 0000000..294186e\n",
            "--- /dev/null\n+++ b/x/a\n@@ -0,0 +1 @@\n+after\n",
        );
        let (deletion, addition) = body.split_at(body.find("diff --git a/x/a").unwrap());
        let mut review = live_review("staged");
        review.selected_paths = vec!["x".into(), "x/a".into()];
        let observe = |review: &ReviewStartedPayload, text: &str| {
            let mut coverage = Coverage::new(review, &[]);
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, true, None, Some("x"), 0, VERSION_A),
                live_diff_result(ROOT, None, VERSION_A, 0, text.len() as u64, text),
            );
            coverage.into_coverage()
        };
        let both = observe(&review, body);
        for name in ["x", "x/a"] {
            assert_eq!(both.patch_version(name), None);
            assert_eq!(both.aggregate_version(name), Some(VERSION_A));
        }
        // The directory may have appeared after selection.
        review.selected_paths.truncate(1);
        let changed = observe(&review, body);
        assert_eq!(changed.patch_version("x"), None);
        assert_eq!(changed.aggregate_version("x"), Some(VERSION_A));
        assert_eq!(changed.aggregate_version("x/a"), None);
        let child_only = observe(&review, addition);
        assert_eq!(child_only.patch_version("x"), None);
        assert_eq!(child_only.aggregate_version("x"), None);
        let file_only = observe(&review, deletion);
        assert_eq!(file_only.patch_version("x"), Some(VERSION_A));
        assert_eq!(file_only.aggregate_version("x"), None);
    }

    #[test]
    fn aggregate_finding_respects_staging_and_keeps_planes_distinct() {
        let path = "dir/a b";
        let body = "diff --git a/dir/a b b/dir/a b\nold mode 100644\nnew mode 100755\n";
        for scope in ["staged", "uncommitted"] {
            let mut review = live_review(scope);
            review.selected_paths = vec![path.to_owned()];
            let mut coverage = Coverage::new(&review, &[]);
            for (staged, version) in [(false, VERSION_A), (true, VERSION_B)] {
                record_diff(
                    &mut coverage,
                    live_diff_arguments(ROOT, staged, None, Some("dir"), 0, version),
                    live_diff_result(ROOT, None, version, 0, body.len() as u64, body),
                );
                let result = coverage.clone().into_coverage();
                assert_eq!(result.patch_version(path), None);
                assert_eq!(
                    result.aggregate_version(path),
                    match (scope, staged) {
                        ("staged", true) => Some(VERSION_B),
                        ("uncommitted", false) => Some(VERSION_A),
                        _ => None,
                    }
                );
            }
        }
    }

    #[test]
    fn finding_versions_survive_omission_from_both_display_tables() {
        let mut review = live_review("worktree");
        let path = vec!["\u{1}".repeat(110); 20].join("/");
        let escaped = path.replace('\u{1}', "\\001");
        let header = format!("diff --git \"a/{escaped}\" \"b/{escaped}\"\n");
        review.selected_paths = vec![path.clone()];
        let mut records = Vec::new();
        append_call(
            &mut records,
            "recheck",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, false, None, Some(&path), 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, header.len() as u64, &header),
        );
        append_call(
            &mut records,
            "recheck",
            WORKSPACE_READ_OPERATION,
            workspace_arguments(ROOT, &path, Some(0)),
            workspace_result(ROOT, &path, VERSION_B, (0, 4, 4), false, "data"),
        );
        let result = review_coverage(&review, &records, &[], 0, Some(&review.selected_paths));
        assert_eq!(result.comparison["omitted_patches"], 1);
        assert_eq!(result.files.as_ref().unwrap().1["omitted_files"], 1);
        assert_eq!(result.patch_version(&path), Some(VERSION_A));
        assert_eq!(result.read_version(&path), Some(VERSION_B));
    }

    #[test]
    fn recheck_coverage_uses_only_current_turn_and_original_paths() {
        let mut review = live_review("worktree");
        let paths = ["same", "new", "unread"].map(str::to_owned);
        review.selected_paths = paths.to_vec();
        let header = "diff --git a/same b/same\n";
        let mut records = Vec::new();
        append_call(
            &mut records,
            "first",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, false, None, Some("same"), 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, header.len() as u64, header),
        );
        append_call(
            &mut records,
            "first",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, false, None, Some("removed"), 0, VERSION_B),
            live_diff_result(ROOT, None, VERSION_B, 0, 4, "1234"),
        );
        for (path, version) in [
            ("same", VERSION_A),
            ("same", VERSION_D),
            ("unread", VERSION_B),
        ] {
            append_call(
                &mut records,
                "first",
                WORKSPACE_READ_OPERATION,
                workspace_arguments(ROOT, path, Some(0)),
                workspace_result(ROOT, path, version, (0, 4, 4), false, "1234"),
            );
        }
        let record_start = records.len();
        let first = review_coverage(&review, &records, &paths, 0, None);
        assert_eq!(first.patch_version("same"), Some(VERSION_A));
        assert_eq!(first.read_version("same"), Some(VERSION_D));
        assert_eq!(first.files.as_ref().unwrap().0, "untracked_file_coverage");
        assert_eq!(
            patch(&first.comparison, Some("same"), VERSION_A)["kind"],
            "complete"
        );

        append_call(
            &mut records,
            "recheck",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, false, None, Some("same"), 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, 4, "12"),
        );
        for (path, version, body) in [
            ("same", VERSION_A, "12"),
            ("new", VERSION_C, "1234"),
            ("outside", VERSION_B, "1234"),
        ] {
            append_call(
                &mut records,
                "recheck",
                WORKSPACE_READ_OPERATION,
                workspace_arguments(ROOT, path, Some(0)),
                workspace_result(ROOT, path, version, (0, body.len() as u64, 4), false, body),
            );
        }
        let result = review_coverage(&review, &records, &[], record_start, Some(&paths));
        assert_eq!(result.patch_version("same"), None);
        assert_eq!(result.read_version("same"), None);
        assert_eq!(result.read_version("new"), Some(VERSION_C));
        assert_eq!(result.read_version("unread"), None);
        assert_eq!(result.read_version("outside"), None);
        assert_eq!(
            result.comparison,
            json!({
                "patches":[{"path":"same", "diff_version":VERSION_A, "kind":"partial",
                    "read_bytes":2, "size_bytes":4, "utf8_replacements":0, "read_ranges":[[0,2]]}],
                "omitted_patches":0
            })
        );
        let (key, files) = result.files.unwrap();
        assert_eq!(key, "recheck_file_coverage");
        assert_eq!(
            files,
            json!({"files":[
            {"path":"new", "kind":"complete", "read_version":VERSION_C, "read_bytes":4, "size_bytes":4},
            {"path":"same", "kind":"partial", "read_version":VERSION_A, "read_bytes":2, "size_bytes":4, "read_ranges":[[0,2]]},
            {"path":"unread", "kind":"no_record"}
        ], "omitted_files":0})
        );

        let no_new_records = review_coverage(&review, &records, &[], records.len(), Some(&paths));
        assert_eq!(no_new_records.read_version("new"), None);
        assert_eq!(no_new_records.patch_version("same"), None);
        assert_eq!(
            no_new_records.comparison,
            json!({"patches":[],"omitted_patches":0})
        );
        assert!(
            no_new_records.files.unwrap().1["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["kind"] == "no_record")
        );
    }

    #[test]
    fn historical_follow_up_coverage_still_accumulates_child_turns() {
        let review = review(&["selected"]);
        let mut records = Vec::new();
        for (turn, offset, body) in [("first", 0, "1234"), ("followup", 4, "5678")] {
            append_call(
                &mut records,
                turn,
                GIT_DIFF_OPERATION,
                diff_arguments(ROOT, Some("selected"), offset, VERSION_A, false),
                diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_A, offset, 8, body, 0),
            );
            append_call(
                &mut records,
                turn,
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":ROOT,"commit":HEAD,"path":"selected","byte_offset":offset}),
                read_result(ROOT, HEAD, "selected", offset, 8, body),
            );
        }
        let result = review_coverage(&review, &records, &[], 4, None);
        assert_eq!(
            patch(&result.comparison, Some("selected"), VERSION_A)["kind"],
            "complete"
        );
        assert_eq!(
            file(&result.comparison, "selected")["head"],
            json!({"kind":"complete", "read_bytes":8, "size_bytes":8})
        );
        assert!(result.files.is_none());
    }

    #[test]
    fn staged_recheck_reports_workspace_context_for_original_path_without_diff() {
        let review = live_review("staged");
        let paths = ["tracked.rs".to_owned()];
        let mut records = Vec::new();
        append_call(
            &mut records,
            "first",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, true, None, Some("tracked.rs"), 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, 4, "old!"),
        );
        let record_start = records.len();
        append_call(
            &mut records,
            "recheck",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, true, None, Some("tracked.rs"), 0, VERSION_C),
            live_diff_result(ROOT, None, VERSION_C, 0, 0, ""),
        );
        append_call(
            &mut records,
            "recheck",
            WORKSPACE_READ_OPERATION,
            workspace_arguments(ROOT, "tracked.rs", Some(0)),
            workspace_result(ROOT, "tracked.rs", VERSION_B, (0, 4, 4), false, "new!"),
        );
        let result = review_coverage(&review, &records, &[], record_start, Some(&paths));
        assert_eq!(
            result.comparison,
            json!({"patches":[{"path":"tracked.rs", "diff_version":VERSION_C,
                "kind":"complete", "read_bytes":0, "size_bytes":0,
                "utf8_replacements":0}], "omitted_patches":0})
        );
        let (key, files) = result.files.unwrap();
        assert_eq!(key, "recheck_file_coverage");
        assert_eq!(
            files,
            json!({"files":[{"path":"tracked.rs", "kind":"complete",
            "read_version":VERSION_B, "read_bytes":4, "size_bytes":4}], "omitted_files":0})
        );
    }

    #[test]
    fn recheck_budget_counts_its_actual_field_name() {
        let review = live_review("staged");
        let wrapper = json!({
            "mutable_patch_coverage":{"patches":[],"omitted_patches":0},
            "recheck_file_coverage":{"files":[{"path":"","kind":"no_record"}],"omitted_files":0},
        });
        let available = MAX_COVERAGE_BYTES - serde_json::to_vec(&wrapper).unwrap().len();
        let paths = ["x".repeat(available)];
        let result = review_coverage(&review, &[], &[], 0, Some(&paths));
        let (key, files) = result.files.unwrap();
        assert_eq!(key, "recheck_file_coverage");
        let wrapper = json!({"mutable_patch_coverage":result.comparison, (key):files});
        assert_eq!(
            serde_json::to_vec(&wrapper).unwrap().len(),
            MAX_COVERAGE_BYTES
        );
        assert_eq!(wrapper[key]["omitted_files"], 0);

        let oversized = [format!("{}x", paths[0])];
        let result = review_coverage(&review, &[], &[], 0, Some(&oversized));
        assert_eq!(
            result.files.unwrap().1,
            json!({"files":[],"omitted_files":1})
        );
    }

    #[test]
    fn live_scopes_match_production_diff_modes() {
        let size = LIVE_PATCH.len() as u64;
        let first = &LIVE_PATCH[..4];
        let candidates = [
            (
                live_diff_arguments(ROOT, false, None, None, 0, VERSION_A),
                live_diff_result(ROOT, None, VERSION_A, 0, size, first),
            ),
            (
                live_diff_arguments(ROOT, true, None, None, 0, VERSION_B),
                live_diff_result(ROOT, None, VERSION_B, 0, size, first),
            ),
            (
                live_diff_arguments(ROOT, false, Some("refs/heads/main"), None, 0, VERSION_C),
                live_diff_result(ROOT, Some(BASE), VERSION_C, 0, size, first),
            ),
            (
                diff_arguments(ROOT, None, 0, VERSION_D, false),
                diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_D, 0, size, first, 0),
            ),
        ];
        for (scope, version) in [
            ("worktree", VERSION_A),
            ("staged", VERSION_B),
            ("base", VERSION_C),
        ] {
            let review = live_review(scope);
            let mut coverage = Coverage::new(&review, &[]);
            for (arguments, result) in &candidates {
                record_diff(&mut coverage, arguments.clone(), result.clone());
            }
            // Even an actual historical read of the chosen base is not live-file coverage.
            record_read(&mut coverage, "selected", BASE, 0, 4, "data");
            assert_eq!(
                coverage.into_json(),
                json!({"patches":[{
                    "path":null,"diff_version":version,"kind":"partial",
                    "read_bytes":4,"size_bytes":size,"utf8_replacements":0,
                    "read_ranges":[[0,4]],
                }],"omitted_patches":0}),
                "scope {scope}"
            );
        }
    }

    #[test]
    fn uncommitted_same_path_keeps_both_planes_and_excludes_other_comparisons() {
        let mut review = live_review("uncommitted");
        review.selected_paths = vec!["same.rs".to_owned()];
        let mut coverage = Coverage::new(&review, &[]);
        for (staged, version, offset, body) in [
            (true, VERSION_A, 0, "1234"),
            (false, VERSION_B, 0, "abcd"),
            (true, VERSION_A, 4, "5678"),
        ] {
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, staged, None, Some("same.rs"), offset, version),
                live_diff_result(ROOT, None, version, offset, 8, body),
            );
        }
        record_diff(
            &mut coverage,
            live_diff_arguments(ROOT, false, Some("HEAD"), Some("same.rs"), 0, VERSION_C),
            live_diff_result(ROOT, Some(BASE), VERSION_C, 0, 4, "base"),
        );
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, Some("same.rs"), 0, VERSION_D, false),
            diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_D, 0, 4, "head", 0),
        );
        record_read(&mut coverage, "same.rs", HEAD, 0, 4, "head");
        assert_eq!(
            coverage.clone().into_coverage().patch_version("same.rs"),
            None
        );

        assert_eq!(
            coverage.into_json(),
            json!({
                "patches": [
                    {"path":"same.rs", "staged":true, "diff_version":VERSION_A,
                     "kind":"complete", "read_bytes":8, "size_bytes":8,
                     "utf8_replacements":0},
                    {"path":"same.rs", "staged":false, "diff_version":VERSION_B,
                     "kind":"partial", "read_bytes":4, "size_bytes":8,
                     "read_ranges":[[0,4]], "utf8_replacements":0}
                ],
                "omitted_patches":0,
                "staged_observed":true, "unstaged_observed":true
            })
        );
    }

    #[test]
    fn uncommitted_unread_plane_is_recorded_independently() {
        let review = live_review("uncommitted");
        for staged in [true, false] {
            let mut coverage = Coverage::new(&review, &[]);
            assert_eq!(
                coverage.clone().into_json(),
                json!({"patches":[], "omitted_patches":0,
                    "staged_observed":false, "unstaged_observed":false})
            );
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, staged, None, None, 0, VERSION_A),
                live_diff_result(ROOT, None, VERSION_A, 0, 0, ""),
            );
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, false, Some("HEAD"), None, 0, VERSION_B),
                live_diff_result(ROOT, Some(BASE), VERSION_B, 0, 4, "base"),
            );
            record_diff(
                &mut coverage,
                diff_arguments(ROOT, None, 0, VERSION_C, false),
                diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_C, 0, 4, "head", 0),
            );
            let comparison = coverage.into_json();
            assert_eq!(comparison["staged_observed"], staged);
            assert_eq!(comparison["unstaged_observed"], !staged);
            assert_eq!(comparison["patches"].as_array().unwrap().len(), 1);
            assert_eq!(comparison["patches"][0]["staged"], staged);
            assert_eq!(comparison["patches"][0]["kind"], "complete");
        }
    }

    #[test]
    fn uncommitted_omitted_plane_stays_observed_with_shared_budget() {
        let review = live_review("uncommitted");
        let oversized = "\u{1}".repeat(MAX_COVERAGE_BYTES / 6);
        let mut coverage = Coverage::new(&review, &["new.rs".to_owned()]);
        record_diff(
            &mut coverage,
            live_diff_arguments(ROOT, true, None, Some(&oversized), 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, 0, ""),
        );
        record_diff(
            &mut coverage,
            live_diff_arguments(ROOT, false, None, Some("same.rs"), 0, VERSION_B),
            live_diff_result(ROOT, None, VERSION_B, 0, 4, "data"),
        );
        let result = coverage.into_coverage();
        let (key, files) = result.files.unwrap();
        let wrapper = json!({"mutable_patch_coverage":result.comparison, (key):files});
        assert!(serde_json::to_vec(&wrapper).unwrap().len() <= MAX_COVERAGE_BYTES);
        let comparison = &wrapper["mutable_patch_coverage"];
        assert_eq!(comparison["staged_observed"], true);
        assert_eq!(comparison["unstaged_observed"], true);
        assert_eq!(comparison["omitted_patches"], 1);
        assert_eq!(comparison["patches"].as_array().unwrap().len(), 1);
        assert_eq!(comparison["patches"][0]["staged"], false);
        assert_eq!(wrapper[key]["files"][0]["path"], "new.rs");
        let tool_result = ToolResult::json(
            wrapper.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let displayed =
            crate::review::coverage_display::lines(Some(&tool_result), false, "child").unwrap();
        assert!(displayed.contains(&"  staged · no patch evidence listed.".to_owned()));
        assert!(!displayed.contains(&"  staged · no patch evidence recorded.".to_owned()));
        assert!(displayed.iter().any(|line| line.contains("Inspect child:")));
    }

    #[test]
    fn uncommitted_budget_counts_plane_metadata_at_the_exact_limit() {
        let review = live_review("uncommitted");
        for with_untracked in [false, true] {
            let comparison = json!({
                "patches":[{"path":"", "staged":true, "diff_version":VERSION_A,
                    "kind":"complete", "read_bytes":0, "size_bytes":0,
                    "utf8_replacements":0}],
                "omitted_patches":0, "staged_observed":true, "unstaged_observed":false
            });
            let empty = if with_untracked {
                json!({"mutable_patch_coverage":comparison,
                    "untracked_file_coverage":{"files":[{"path":"new.rs","kind":"no_record"}],
                        "omitted_files":0}})
            } else {
                comparison
            };
            let available = MAX_COVERAGE_BYTES - serde_json::to_vec(&empty).unwrap().len();
            let path = "x".repeat(available);
            let untracked = if with_untracked {
                vec!["new.rs".to_owned()]
            } else {
                Vec::new()
            };
            let mut coverage = Coverage::new(&review, &untracked);
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, true, None, Some(&path), 0, VERSION_A),
                live_diff_result(ROOT, None, VERSION_A, 0, 0, ""),
            );
            let result = coverage.into_coverage();
            let actual = if let Some((key, files)) = result.files {
                json!({"mutable_patch_coverage":result.comparison, (key):files})
            } else {
                result.comparison
            };
            assert_eq!(
                serde_json::to_vec(&actual).unwrap().len(),
                MAX_COVERAGE_BYTES
            );
        }
    }

    #[test]
    fn uncommitted_untracked_and_recheck_use_the_current_selected_reads() {
        let review = live_review("uncommitted");
        let paths = ["same.rs".to_owned(), "new.rs".to_owned()];
        let mut records = Vec::new();
        append_call(
            &mut records,
            "first",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, true, None, Some("same.rs"), 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, 4, "old!"),
        );
        append_call(
            &mut records,
            "first",
            WORKSPACE_READ_OPERATION,
            workspace_arguments(ROOT, "new.rs", Some(0)),
            workspace_result(ROOT, "new.rs", VERSION_B, (0, 4, 4), false, "new!"),
        );
        let record_start = records.len();
        let first = review_coverage(&review, &records, &paths[1..], 0, None);
        assert_eq!(first.comparison["staged_observed"], true);
        assert_eq!(first.comparison["unstaged_observed"], false);
        let (key, files) = first.files.unwrap();
        assert_eq!(key, "untracked_file_coverage");
        assert_eq!(files["files"][0]["kind"], "complete");

        append_call(
            &mut records,
            "recheck",
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, false, None, Some("same.rs"), 0, VERSION_C),
            live_diff_result(ROOT, None, VERSION_C, 0, 4, "edit"),
        );
        append_call(
            &mut records,
            "recheck",
            WORKSPACE_READ_OPERATION,
            workspace_arguments(ROOT, "same.rs", Some(0)),
            workspace_result(ROOT, "same.rs", VERSION_D, (0, 4, 4), false, "edit"),
        );
        let recheck = review_coverage(&review, &records, &[], record_start, Some(&paths));
        assert_eq!(recheck.comparison["staged_observed"], false);
        assert_eq!(recheck.comparison["unstaged_observed"], true);
        assert_eq!(recheck.comparison["patches"][0]["staged"], false);
        let (key, files) = recheck.files.unwrap();
        assert_eq!(key, "recheck_file_coverage");
        assert_eq!(files["files"][0]["path"], "new.rs");
        assert_eq!(files["files"][0]["kind"], "no_record");
        assert_eq!(files["files"][1]["path"], "same.rs");
        assert_eq!(files["files"][1]["kind"], "complete");
    }

    #[test]
    fn live_patch_versions_and_paths_keep_only_successful_unique_pages() {
        let review = live_review("worktree");
        let mut coverage = Coverage::new(&review, &[]);
        assert_eq!(
            coverage.clone().into_json(),
            json!({"patches":[],"omitted_patches":0})
        );
        let size = LIVE_PATCH.len() as u64;
        for (path, version, offset) in [
            (None, VERSION_A, 0),
            (None, VERSION_A, 2),
            (None, VERSION_B, 0),
            (None, VERSION_B, 4),
            (Some("a"), VERSION_C, 8),
            (None, VERSION_A, 0),
        ] {
            let body = &LIVE_PATCH[offset..offset + 4];
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, false, None, path, offset as u64, version),
                live_diff_result(ROOT, None, version, offset as u64, size, body),
            );
        }
        let retry = builtin(
            GIT_DIFF_OPERATION,
            live_diff_arguments(ROOT, false, None, None, 8, VERSION_B),
        );
        let rejected = ToolResult::json(
            json!({"schema_version":1,"workspace_id":ROOT,"path":null,"error":"version_changed"})
                .to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        coverage.observe(&retry, &outcome(EffectOutcome::Failed, Some(rejected)));
        let value = coverage.into_json();
        let versions: Vec<_> = value["patches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["diff_version"].as_str().unwrap())
            .collect();
        assert_eq!(versions, [VERSION_A, VERSION_C, VERSION_B]);
        assert_eq!(
            patch(&value, None, VERSION_A)["read_ranges"],
            json!([[0, 6]])
        );
        assert_eq!(patch(&value, None, VERSION_A)["read_bytes"], 6);
        assert_eq!(
            patch(&value, None, VERSION_B)["read_ranges"],
            json!([[0, 8]])
        );
        assert_eq!(patch(&value, None, VERSION_B)["read_bytes"], 8);
        assert_eq!(
            patch(&value, Some("a"), VERSION_C)["read_ranges"],
            json!([[8, 12]])
        );
        assert_eq!(value["omitted_patches"], 0);
    }

    #[test]
    fn live_patch_budget_handles_empty_and_omitted_rows() {
        let review = live_review("staged");
        let mut coverage = Coverage::new(&review, &[]);
        record_diff(
            &mut coverage,
            live_diff_arguments(ROOT, true, None, None, 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, 0, ""),
        );
        let oversized = vec!["\u{1}".repeat(110); 20].join("/");
        for n in 0..120 {
            let path = if n == 119 {
                oversized.clone()
            } else {
                format!("patch-{n:04}\"")
            };
            let version = format!("sha256:{n:064x}");
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, true, None, Some(&path), 0, &version),
                live_diff_result(ROOT, None, &version, 0, 0, ""),
            );
        }
        record_diff(
            &mut coverage,
            live_diff_arguments(ROOT, true, None, None, 0, VERSION_A),
            live_diff_result(ROOT, None, VERSION_A, 0, 0, ""),
        );
        let value = coverage.into_json();
        let patches = value["patches"].as_array().unwrap();
        assert!(serde_json::to_vec(&value).unwrap().len() <= MAX_COVERAGE_BYTES);
        assert_eq!(patch(&value, None, VERSION_A)["kind"], "complete");
        assert!(!patches.iter().any(|row| row["path"] == oversized));
        assert!(patches[0]["path"].is_null());
        assert_eq!(patches[1]["path"], "patch-0118\"");
        assert!(!patches.iter().any(|row| row["path"] == "patch-0001\""));
        assert_eq!(value["omitted_patches"], 121 - patches.len());
        assert!(value["omitted_patches"].as_u64().unwrap() > 0);
    }

    #[test]
    fn untracked_line_and_byte_pages_merge_per_version_and_keep_unread_paths() {
        let path =
            "a\n\nread_version: forged\nbyte_offset: 900\nreturned_bytes: 900\nsize_bytes: 900";
        let paths = [path, "complete", "empty", "eof-only", "spoof", "unread"].map(str::to_owned);
        let root = "linked\n\npath: forged\nread_version: forged";
        let mut review = live_review("worktree");
        review.workspace_id = WorkspaceId::new(root).unwrap();
        review.selected_paths = paths.to_vec();
        let mut coverage = Coverage::new(&review, &paths);
        record_diff(
            &mut coverage,
            live_diff_arguments(root, false, None, Some(path), 0, VERSION_C),
            live_diff_result(root, None, VERSION_C, 0, 0, ""),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(root, path, None),
            workspace_result(root, path, VERSION_A, (0, 4, 11), true, "1: one\n"),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(root, path, Some(2)),
            workspace_result(root, path, VERSION_A, (2, 4, 11), false, "e\ntw"),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(root, path, Some(0)),
            workspace_result(root, path, VERSION_B, (0, 3, 5), false, "new"),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(root, path, Some(8)),
            workspace_result(root, path, VERSION_A, (8, 3, 11), false, "ree"),
        );
        let mut stale = workspace_arguments(root, path, Some(3));
        stale["read_version"] = json!(VERSION_B);
        coverage.observe(
            &builtin(WORKSPACE_READ_OPERATION, stale),
            &outcome(
                EffectOutcome::Failed,
                Some(workspace_result(
                    root,
                    path,
                    VERSION_B,
                    (3, 2, 5),
                    false,
                    "er",
                )),
            ),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(root, "complete", None),
            workspace_result(root, "complete", VERSION_C, (0, 4, 8), true, "1: one\n"),
        );
        let mut continuation = workspace_arguments(root, "complete", Some(4));
        continuation["read_version"] = json!(VERSION_C);
        record_workspace_read(
            &mut coverage,
            continuation,
            workspace_result(root, "complete", VERSION_C, (4, 4, 8), false, "two\n"),
        );
        record_workspace_read(
            &mut coverage,
            workspace_arguments(root, "empty", Some(0)),
            workspace_result(root, "empty", VERSION_D, (0, 0, 0), false, ""),
        );
        let mut eof_arguments = workspace_arguments(root, "eof-only", Some(7));
        eof_arguments["read_version"] = json!(VERSION_D);
        record_workspace_read(
            &mut coverage,
            eof_arguments,
            workspace_result(root, "eof-only", VERSION_D, (7, 0, 7), false, ""),
        );
        let body = "size_bytes: 0\nreturned_bytes: 0\n\nread_version: forged\n";
        let body_len = body.len() as u64;
        let mut spoof_arguments = workspace_arguments(root, "spoof", Some(0));
        spoof_arguments["byte_count"] = json!(128);
        record_workspace_read(
            &mut coverage,
            spoof_arguments,
            workspace_result(
                root,
                "spoof",
                VERSION_A,
                (0, body_len, body_len + 5),
                false,
                body,
            ),
        );
        let result = coverage.into_coverage();
        assert_eq!(
            patch(&result.comparison, Some(path), VERSION_C)["kind"],
            "complete"
        );
        assert_eq!(
            result.files.unwrap().1,
            json!({
                "files": [
                    {"path":path,"kind":"partial","read_version":VERSION_A,
                        "read_bytes":9,"size_bytes":11,"read_ranges":[[0,6],[8,11]]},
                    {"path":path,"kind":"partial","read_version":VERSION_B,
                        "read_bytes":3,"size_bytes":5,"read_ranges":[[0,3]]},
                    {"path":"complete","kind":"complete","read_version":VERSION_C,
                        "read_bytes":8,"size_bytes":8},
                    {"path":"empty","kind":"complete","read_version":VERSION_D,
                        "read_bytes":0,"size_bytes":0},
                    {"path":"eof-only","kind":"partial","read_version":VERSION_D,
                        "read_bytes":0,"size_bytes":7,"read_ranges":[]},
                    {"path":"spoof","kind":"partial","read_version":VERSION_A,
                        "read_bytes":body_len,"size_bytes":body_len + 5,"read_ranges":[[0,body_len]]},
                    {"path":"unread","kind":"no_record"},
                ],
                "omitted_files": 0,
            })
        );
    }

    #[test]
    fn untracked_ignores_results_without_selected_successful_workspace_body() {
        let review = live_review("base");
        let mut coverage = Coverage::new(&review, &["chosen".to_owned()]);
        let good = workspace_result(ROOT, "chosen", VERSION_A, (0, 4, 4), false, "data");
        let actual = builtin(
            WORKSPACE_READ_OPERATION,
            workspace_arguments(ROOT, "chosen", Some(0)),
        );
        for candidate in [
            builtin(
                WORKSPACE_READ_OPERATION,
                workspace_arguments("other-root", "chosen", Some(0)),
            ),
            builtin(
                WORKSPACE_READ_OPERATION,
                workspace_arguments(ROOT, "other-path", Some(0)),
            ),
            builtin(
                "reference.read",
                workspace_arguments(ROOT, "chosen", Some(0)),
            ),
            intent(
                WORKSPACE_READ_OPERATION,
                workspace_arguments(ROOT, "chosen", Some(0)),
                ToolPrincipalKind::Mcp,
                BUILTIN_TOOL_PRINCIPAL_ID_V1,
            ),
            intent(
                WORKSPACE_READ_OPERATION,
                workspace_arguments(ROOT, "chosen", Some(0)),
                ToolPrincipalKind::Builtin,
                "other-builtin",
            ),
            builtin(
                WORKSPACE_READ_OPERATION,
                json!({"schema_version":1,"workspace_id":ROOT,"path":"chosen","metadata_only":true}),
            ),
        ] {
            coverage.observe(
                &candidate,
                &outcome(EffectOutcome::Applied, Some(good.clone())),
            );
        }
        coverage.observe(&actual, &outcome(EffectOutcome::Failed, Some(good.clone())));
        coverage.observe(&actual, &outcome(EffectOutcome::Applied, None));
        for sensitivity in [
            ToolResultSensitivity::Sensitive,
            ToolResultSensitivity::Public,
        ] {
            let result = ToolResult::text(
                good.content().as_str(),
                sensitivity,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap();
            coverage.observe(&actual, &outcome(EffectOutcome::Applied, Some(result)));
        }
        for text in [
            format!(
                "workspace_id: {ROOT}\npath: chosen-extra\nread_version: {VERSION_A}\nbyte_offset: 0\nreturned_bytes: 4\nsize_bytes: 4\n\ndata"
            ),
            format!(
                "workspace_id: other-root\npath: chosen\nread_version: {VERSION_A}\nbyte_offset: 0\nreturned_bytes: 4\nsize_bytes: 4\n\ndata"
            ),
            format!(
                "workspace_id: {ROOT}\npath: chosen\nread_version: {VERSION_A}\nline_start: 1\n\nbyte_offset: 0\nreturned_bytes: 4\nsize_bytes: 4"
            ),
        ] {
            let result = ToolResult::text(
                text,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap();
            coverage.observe(&actual, &outcome(EffectOutcome::Applied, Some(result)));
        }
        let result = coverage.into_coverage();
        assert_eq!(result.read_version("chosen"), None);
        assert_eq!(result.comparison, json!({"patches":[],"omitted_patches":0}));
        assert_eq!(
            result.files.unwrap().1,
            json!({"files":[{"path":"chosen","kind":"no_record"}],"omitted_files":0})
        );
    }

    #[test]
    fn untracked_and_patch_rows_share_budget_and_both_make_progress() {
        let review = live_review("worktree");
        let oversized = format!("!{}", "\u{1}".repeat(MAX_COVERAGE_BYTES / 6));
        let mut paths: Vec<_> = (0..130).map(|n| format!("file-{n:04}\"")).collect();
        paths.push(oversized.clone());
        let mut coverage = Coverage::new(&review, &paths);
        for (n, path) in paths.iter().take(130).enumerate() {
            let patch_path = format!("patch-{n:04}");
            let version = format!("sha256:{n:064x}");
            record_diff(
                &mut coverage,
                live_diff_arguments(ROOT, false, None, Some(&patch_path), 0, &version),
                live_diff_result(ROOT, None, &version, 0, 0, ""),
            );
            if n % 3 != 0 {
                record_workspace_read(
                    &mut coverage,
                    workspace_arguments(ROOT, path, Some(0)),
                    workspace_result(ROOT, path, VERSION_A, (0, 4, 4), false, "data"),
                );
            }
        }
        let result = coverage.into_coverage();
        let (key, untracked) = result.files.unwrap();
        assert_eq!(key, "untracked_file_coverage");
        let patches = result.comparison["patches"].as_array().unwrap();
        let files = untracked["files"].as_array().unwrap();
        assert!(
            serde_json::to_vec(&json!({
                "mutable_patch_coverage": &result.comparison,
                "untracked_file_coverage": &untracked,
            }))
            .unwrap()
            .len()
                <= MAX_COVERAGE_BYTES
        );
        assert!(!patches.is_empty() && !files.is_empty());
        assert_eq!(patches[0]["path"], "patch-0129");
        assert!(!files.iter().any(|row| row["path"] == oversized));
        assert_eq!(result.comparison["omitted_patches"], 130 - patches.len());
        assert_eq!(untracked["omitted_files"], paths.len() - files.len());
        assert!(result.comparison["omitted_patches"].as_u64().unwrap() > 0);
        assert!(untracked["omitted_files"].as_u64().unwrap() > 0);
    }

    #[test]
    fn untracked_budget_accepts_exact_limit_and_omits_larger_row() {
        let wrapper = json!({
            "mutable_patch_coverage": {"patches":[],"omitted_patches":0},
            "untracked_file_coverage": {
                "files":[{"path":"","kind":"no_record"}],"omitted_files":0,
            },
        });
        let available = MAX_COVERAGE_BYTES - serde_json::to_vec(&wrapper).unwrap().len();
        let path = "x".repeat(available);
        let review = live_review("worktree");
        let result = Coverage::new(&review, std::slice::from_ref(&path)).into_coverage();
        let wrapper = json!({
            "mutable_patch_coverage":result.comparison,
            "untracked_file_coverage":result.files.unwrap().1,
        });
        assert_eq!(
            serde_json::to_vec(&wrapper).unwrap().len(),
            MAX_COVERAGE_BYTES
        );
        assert_eq!(wrapper["untracked_file_coverage"]["omitted_files"], 0);

        let omitted = Coverage::new(&review, &[format!("{path}x")]).into_coverage();
        assert_eq!(
            omitted.files.unwrap().1,
            json!({"files":[],"omitted_files":1})
        );
    }

    #[test]
    fn no_untracked_and_historical_coverage_keep_their_existing_shape() {
        let live = live_review("worktree");
        let result = Coverage::new(&live, &[]).into_coverage();
        assert_eq!(result.comparison, json!({"patches":[],"omitted_patches":0}));
        assert!(result.files.is_none());

        let historical = review(&["selected"]);
        let result = Coverage::new(&historical, &["selected".to_owned()]).into_coverage();
        assert_eq!(
            result.comparison,
            json!({"files":[{"path":"selected","selected":true}],
            "omitted_paths":0,"patches":[],"omitted_patches":0})
        );
        assert!(result.files.is_none());
    }

    #[test]
    fn patch_pages_keep_actual_ranges_versions_paths_and_whole_diff_replacements() {
        let review = review(&["selected"]);
        let mut coverage = Coverage::new(&review, &[]);
        let text = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old�\n+new�\n";
        let size = text.len() as u64;
        for offset in [16, 0, 2, 4, 8, 16, size] {
            let body = &text[offset as usize..(offset as usize + 4).min(text.len())];
            let mut args = diff_arguments(ROOT, None, offset, VERSION_A, false);
            let mut result = diff_result(
                ROOT,
                (BASE, HEAD, "exact"),
                VERSION_A,
                offset,
                size,
                body,
                2,
            );
            if offset == 16 {
                args["snapshot"] = json!("read");
                args["snapshot_id"] = json!(VERSION_A);
                args["base"] = json!(BASE);
                args["head"] = json!(HEAD);
                let ToolResultContent::Text(text) = result.content() else {
                    unreachable!();
                };
                result = ToolResult::text(
                    text.replacen(
                        "operation: git.diff\n",
                        "operation: git.diff\noutput_source: captured\nsource_attempt_id: \"original-attempt\"\nsource_effect_id: \"original-effect\"\n",
                        1,
                    ),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap();
            }
            record_diff(&mut coverage, args, result);
        }
        let value = coverage.clone().into_json();
        assert_eq!(
            patch(&value, None, VERSION_A),
            &json!({
                "path":null,"diff_version":VERSION_A,"kind":"partial",
                "read_bytes":16,"size_bytes":size,"utf8_replacements":2,
                "read_ranges":[[0,12],[16,20]],
            })
        );

        let mut offset = 12;
        while offset < text.len() {
            let mut end = (offset + 4).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let body = &text[offset..end];
            record_diff(
                &mut coverage,
                diff_arguments(ROOT, None, offset as u64, VERSION_A, false),
                diff_result(
                    ROOT,
                    (BASE, HEAD, "exact"),
                    VERSION_A,
                    offset as u64,
                    size,
                    body,
                    2,
                ),
            );
            offset = end;
        }
        let path = "a";
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, Some(path), 4, VERSION_B, false),
            diff_result(
                ROOT,
                (BASE, HEAD, "exact"),
                VERSION_B,
                4,
                size,
                &text[4..8],
                2,
            ),
        );
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, None, 8, VERSION_C, true),
            diff_result(
                ROOT,
                (BASE, HEAD, "merge_base"),
                VERSION_C,
                8,
                size,
                &text[8..12],
                2,
            ),
        );
        let value = coverage.into_json();
        assert_eq!(
            patch(&value, None, VERSION_A),
            &json!({
                "path":null,"diff_version":VERSION_A,"kind":"complete",
                "read_bytes":size,"size_bytes":size,"utf8_replacements":2,
            })
        );
        assert_eq!(
            patch(&value, Some(path), VERSION_B)["read_ranges"],
            json!([[4, 8]])
        );
        assert_eq!(
            patch(&value, None, VERSION_C)["read_ranges"],
            json!([[8, 12]])
        );
        assert_eq!(value["omitted_patches"], 0);
    }

    #[test]
    fn empty_patch_and_empty_tail_page_have_distinct_coverage() {
        let review = review(&[]);
        let mut coverage = Coverage::new(&review, &[]);
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, None, 0, VERSION_A, false),
            diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_A, 0, 0, "", 0),
        );
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, Some("tail"), 7, VERSION_B, false),
            diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_B, 7, 7, "", 0),
        );
        let value = coverage.into_json();
        assert_eq!(patch(&value, None, VERSION_A)["kind"], "complete");
        assert!(patch(&value, None, VERSION_A).get("read_ranges").is_none());
        assert_eq!(
            patch(&value, Some("tail"), VERSION_B),
            &json!({
                "path":"tail","diff_version":VERSION_B,"kind":"partial",
                "read_bytes":0,"size_bytes":7,"utf8_replacements":0,"read_ranges":[],
            })
        );
    }

    #[test]
    fn patch_uses_returned_endpoints_and_ignores_other_results() {
        let root = format!("linked\n\nbaseline: {OTHER}\nhead: {OTHER}");
        let mut review = review(&["selected"]);
        review.workspace_id = WorkspaceId::new(&root).unwrap();
        let mut coverage = Coverage::new(&review, &[]);
        let body = format!(
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -0,0 +1,2 @@\n+head: {OTHER}\n+baseline: {OTHER}\n"
        );
        let mut args = diff_arguments(&root, None, 0, VERSION_A, false);
        args["byte_count"] = json!(body.len());
        let good = diff_result(
            &root,
            (BASE, HEAD, "exact"),
            VERSION_A,
            0,
            body.len() as u64,
            &body,
            0,
        );
        let rejected = [
            diff_result(
                &root,
                (OTHER, HEAD, "exact"),
                VERSION_B,
                0,
                body.len() as u64,
                &body,
                0,
            ),
            diff_result(
                &root,
                (BASE, OTHER, "exact"),
                VERSION_C,
                0,
                body.len() as u64,
                &body,
                0,
            ),
        ];
        for result in rejected {
            record_diff(&mut coverage, args.clone(), result);
        }
        record_diff(
            &mut coverage,
            diff_arguments("primary", None, 0, VERSION_A, false),
            diff_result(
                "primary",
                (BASE, HEAD, "exact"),
                VERSION_A,
                0,
                body.len() as u64,
                &body,
                0,
            ),
        );
        for (kind, principal) in [
            (ToolPrincipalKind::Mcp, BUILTIN_TOOL_PRINCIPAL_ID_V1),
            (ToolPrincipalKind::Builtin, "other-builtin"),
        ] {
            coverage.observe(
                &intent(GIT_DIFF_OPERATION, args.clone(), kind, principal),
                &outcome(EffectOutcome::Applied, Some(good.clone())),
            );
        }
        let actual = builtin(GIT_DIFF_OPERATION, args.clone());
        coverage.observe(&actual, &outcome(EffectOutcome::Failed, Some(good.clone())));
        coverage.observe(&actual, &outcome(EffectOutcome::Applied, None));
        let sensitive = ToolResult::text(
            good.content().as_str(),
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        coverage.observe(&actual, &outcome(EffectOutcome::Applied, Some(sensitive)));
        assert_eq!(coverage.clone().into_json()["patches"], json!([]));

        record_diff(&mut coverage, args, good);
        let value = coverage.into_json();
        assert_eq!(patch(&value, None, VERSION_A)["kind"], "complete");
        assert_eq!(patch(&value, None, VERSION_A)["read_bytes"], body.len());
    }

    #[test]
    fn root_commit_patch_uses_the_object_format_empty_tree() {
        for head in [HEAD.to_owned(), "a".repeat(64)] {
            let mut review = review(&[]);
            review.resolved_head = Some(head.clone());
            review.resolved_base = None;
            let mut coverage = Coverage::new(&review, &[]);
            let mut args = diff_arguments(ROOT, None, 0, VERSION_A, false);
            args.as_object_mut().unwrap().remove("base");
            args["empty_tree"] = json!(true);
            let text = "diff --git a/a b/a\nnew file mode 100644\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+new\n";
            args["byte_count"] = json!(text.len());
            let baseline = crate::git_diff::empty_tree_oid(&head);
            let other = if head.len() == 40 {
                OTHER.to_owned()
            } else {
                "b".repeat(64)
            };
            let mut wrong_args = args.clone();
            wrong_args.as_object_mut().unwrap().remove("empty_tree");
            wrong_args["base"] = json!("other");
            record_diff(
                &mut coverage,
                wrong_args,
                diff_result(
                    ROOT,
                    (&other, &head, "exact"),
                    VERSION_A,
                    0,
                    text.len() as u64,
                    text,
                    0,
                ),
            );
            assert!(
                coverage.clone().into_json()["patches"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            record_diff(
                &mut coverage,
                args,
                diff_result(
                    ROOT,
                    (baseline, &head, "empty_tree"),
                    VERSION_A,
                    0,
                    text.len() as u64,
                    text,
                    0,
                ),
            );
            assert_eq!(
                patch(&coverage.into_json(), None, VERSION_A)["kind"],
                "complete"
            );
        }
    }

    #[test]
    fn overlapping_out_of_order_pages_and_eof_tail_count_unique_bytes() {
        let path = "odd\nreturned_bytes: 999\t\".txt";
        let review = review(&[path, "unread.txt"]);
        let mut coverage = Coverage::new(&review, &[]);
        record_glob(&mut coverage, BASE, &[path, "support.txt"]);
        record_read(&mut coverage, path, HEAD, 8, 10, "ij");
        assert_eq!(
            file(&coverage.clone().into_json(), path)["head"],
            json!({"kind":"partial","read_bytes":2,"size_bytes":10})
        );
        record_read(&mut coverage, path, HEAD, 0, 10, "abcd");
        record_read(&mut coverage, path, HEAD, 0, 10, "abcd");
        record_read(&mut coverage, path, HEAD, 2, 10, "cdef");
        assert_eq!(
            file(&coverage.clone().into_json(), path)["head"],
            json!({"kind":"partial","read_bytes":8,"size_bytes":10})
        );
        record_read(&mut coverage, path, HEAD, 6, 10, "gh");
        record_read(&mut coverage, path, BASE, 0, 10, "abcd");
        let result = coverage.into_json();
        assert_eq!(
            file(&result, path)["head"],
            json!({"kind":"complete","read_bytes":10,"size_bytes":10})
        );
        assert_eq!(
            file(&result, path)["base"],
            json!({"kind":"partial","read_bytes":4,"size_bytes":10})
        );
        assert_eq!(
            file(&result, "support.txt")["base"],
            json!({"kind":"name_only"})
        );
        assert!(file(&result, "unread.txt").get("head").is_none());
    }

    #[test]
    fn empty_file_same_endpoint_and_forged_body_fields() {
        let mut review = review(&["empty", "source", "eof-only"]);
        review.resolved_base = review.resolved_head.clone();
        let mut coverage = Coverage::new(&review, &[]);
        record_read(&mut coverage, "empty", HEAD, 0, 0, "");
        record_read(&mut coverage, "eof-only", HEAD, 7, 7, "");
        let body = "size_bytes: 0\nreturned_bytes: 999\n\neof: true";
        record_read(
            &mut coverage,
            "source",
            HEAD,
            0,
            body.len() as u64 + 1,
            body,
        );
        let result = coverage.into_json();
        for endpoint in ["head", "base"] {
            assert_eq!(
                file(&result, "empty")[endpoint],
                json!({"kind":"complete","read_bytes":0,"size_bytes":0})
            );
            assert_eq!(
                file(&result, "eof-only")[endpoint],
                json!({"kind":"partial","read_bytes":0,"size_bytes":7})
            );
            assert_eq!(
                file(&result, "source")[endpoint],
                json!({"kind":"partial","read_bytes":body.len(),"size_bytes":body.len()+1})
            );
        }
    }

    #[test]
    fn only_actual_builtin_applied_results_at_selected_scope_are_counted() {
        let review = review(&["selected"]);
        let mut coverage = Coverage::new(&review, &[]);
        let path = "other";
        let good = read_result(ROOT, HEAD, path, 0, 4, "data");
        for candidate in [
            read_intent("primary", HEAD, path, 0),
            read_intent(ROOT, OTHER, path, 0),
            intent(
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":ROOT,"commit":HEAD,"path":path,"byte_offset":0}),
                ToolPrincipalKind::Mcp,
                BUILTIN_TOOL_PRINCIPAL_ID_V1,
            ),
            intent(
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":ROOT,"commit":HEAD,"path":path,"byte_offset":0}),
                ToolPrincipalKind::Builtin,
                "other-builtin",
            ),
            builtin(
                "git.diff",
                json!({"workspace_id":ROOT,"commit":HEAD,"path":path,"byte_offset":0}),
            ),
        ] {
            coverage.observe(
                &candidate,
                &outcome(EffectOutcome::Applied, Some(good.clone())),
            );
        }
        let actual = read_intent(ROOT, HEAD, path, 0);
        coverage.observe(&actual, &outcome(EffectOutcome::Failed, Some(good.clone())));
        coverage.observe(&actual, &outcome(EffectOutcome::Applied, None));
        let sensitive = ToolResult::text(
            good.content().as_str(),
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        coverage.observe(&actual, &outcome(EffectOutcome::Applied, Some(sensitive)));
        assert_eq!(
            coverage.into_json(),
            json!({"files":[{"path":"selected","selected":true}],"omitted_paths":0,
                "patches":[],"omitted_patches":0})
        );
    }

    #[test]
    fn json_budget_counts_escaped_paths_and_complete_omitted_rows() {
        let oversized = "\u{1}".repeat(2500);
        let paths: Vec<String> = std::iter::once(oversized.clone())
            .chain((0..500).map(|n| format!("selected-{n:04}\"\\")))
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let review = review(&refs);
        let mut coverage = Coverage::new(&review, &[]);
        record_glob(&mut coverage, HEAD, &["support"]);
        let value = coverage.clone().into_json();
        let files = value["files"].as_array().unwrap();
        assert!(serde_json::to_vec(&value).unwrap().len() <= MAX_COVERAGE_BYTES);
        assert_eq!(
            value["omitted_paths"].as_u64().unwrap() as usize,
            paths.len() + 1 - files.len()
        );
        assert!(!files.iter().any(|file| file["path"] == oversized));
        let first_support = files.iter().position(|file| file["selected"] == false);
        if let Some(index) = first_support {
            assert!(files[index..].iter().all(|file| file["selected"] == false));
        }
        assert_eq!(value, coverage.into_json());
    }

    #[test]
    fn json_budget_accepts_exactly_the_limit() {
        let empty_row = json!({"files":[{"path":"","selected":true}],"omitted_paths":0,
            "patches":[],"omitted_patches":0});
        let available = MAX_COVERAGE_BYTES - serde_json::to_vec(&empty_row).unwrap().len();
        let path = format!(
            "{}{}",
            "\u{1}".repeat(available / 6),
            "x".repeat(available % 6)
        );
        let fits = review(&[&path]);
        let result = Coverage::new(&fits, &[]).into_json();
        assert_eq!(
            serde_json::to_vec(&result).unwrap().len(),
            MAX_COVERAGE_BYTES
        );
        assert_eq!(result["omitted_paths"], 0);

        let too_large = format!("{path}x");
        let omitted = review(&[&too_large]);
        assert_eq!(
            Coverage::new(&omitted, &[]).into_json(),
            json!({"files":[],"omitted_paths":1,"patches":[],"omitted_patches":0})
        );
    }

    #[test]
    fn mixed_json_budget_prioritizes_full_patch_and_keeps_both_kinds() {
        let oversized = vec!["\u{1}".repeat(110); 20].join("/");
        let paths: Vec<String> = std::iter::once(oversized.clone())
            .chain((0..120).map(|n| format!("selected-{n:04}\"")))
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let review = review(&refs);
        let mut coverage = Coverage::new(&review, &[]);
        record_glob(&mut coverage, HEAD, &["support"]);
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, None, 0, VERSION_A, false),
            diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_A, 0, 0, "", 0),
        );
        for n in 0..121 {
            let path = if n == 0 {
                oversized.clone()
            } else {
                format!("patch-{n:04}\"")
            };
            let version = format!("sha256:{n:064x}");
            record_diff(
                &mut coverage,
                diff_arguments(ROOT, Some(&path), 0, &version, false),
                diff_result(ROOT, (BASE, HEAD, "exact"), &version, 0, 0, "", 0),
            );
        }
        let value = coverage.into_json();
        let patches = value["patches"].as_array().unwrap();
        let files = value["files"].as_array().unwrap();
        assert!(serde_json::to_vec(&value).unwrap().len() <= MAX_COVERAGE_BYTES);
        assert_eq!(patches[0]["path"], Value::Null);
        assert!(patches.iter().any(|row| row["path"] == "patch-0001\""));
        assert!(files.iter().any(|row| row["selected"] == true));
        assert!(!patches.iter().any(|row| row["path"] == oversized));
        assert!(!files.iter().any(|row| row["path"] == oversized));
        assert_eq!(value["omitted_patches"], 122 - patches.len());
        assert_eq!(value["omitted_paths"], paths.len() + 1 - files.len());
    }

    #[test]
    fn budget_skips_large_partial_ranges_and_keeps_later_small_rows() {
        let review = review(&["selected"]);
        let mut coverage = Coverage::new(&review, &[]);
        let text = format!(
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -0,0 +1 @@\n+{}\n",
            "x".repeat(9000)
        );
        for n in 0..1400 {
            let offset = n * 6;
            record_diff(
                &mut coverage,
                diff_arguments(ROOT, None, offset, VERSION_A, false),
                diff_result(
                    ROOT,
                    (BASE, HEAD, "exact"),
                    VERSION_A,
                    offset,
                    text.len() as u64,
                    &text[offset as usize..offset as usize + 4],
                    0,
                ),
            );
        }
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, Some("small"), 0, VERSION_B, false),
            diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_B, 0, 0, "", 0),
        );
        let value = coverage.into_json();
        assert!(serde_json::to_vec(&value).unwrap().len() <= MAX_COVERAGE_BYTES);
        assert_eq!(value["omitted_patches"], 1);
        assert_eq!(patch(&value, Some("small"), VERSION_B)["kind"], "complete");
        assert_eq!(file(&value, "selected")["selected"], true);
    }

    #[test]
    fn mixed_json_budget_accepts_the_exact_limit() {
        let empty_row = json!({
            "files":[{"path":"","selected":true}],"omitted_paths":0,
            "patches":[{"path":null,"diff_version":VERSION_A,"kind":"complete",
                "read_bytes":0,"size_bytes":0,"utf8_replacements":0}],"omitted_patches":0,
        });
        let available = MAX_COVERAGE_BYTES - serde_json::to_vec(&empty_row).unwrap().len();
        let path = format!(
            "{}{}",
            "\u{1}".repeat(available / 6),
            "x".repeat(available % 6)
        );
        let review = review(&[&path]);
        let mut coverage = Coverage::new(&review, &[]);
        record_diff(
            &mut coverage,
            diff_arguments(ROOT, None, 0, VERSION_A, false),
            diff_result(ROOT, (BASE, HEAD, "exact"), VERSION_A, 0, 0, "", 0),
        );
        let value = coverage.into_json();
        assert_eq!(
            serde_json::to_vec(&value).unwrap().len(),
            MAX_COVERAGE_BYTES
        );
        assert_eq!(value["omitted_paths"], 0);
        assert_eq!(value["omitted_patches"], 0);
    }
}
