//! Explicit, read-only workspace inspection. These queries are not model Tool calls.

mod extract;
pub use extract::CodingHistory;

use crate::git_diff::{GitCommitQueryError, empty_tree_oid, full_oid, git_commit_query_result};
use crate::{
    BackgroundTaskView, ProductView, ProductViewContent, ToolPrincipalKindView, ToolView,
    ToolViewState,
};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, CasBlobReferenceV1, CasSensitivity, IntentDigest,
    LOCAL_REWIND_PRINCIPAL_ID, MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationOperation,
    SessionState, WorkspaceRelativePathV1,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessCaptureEnd, ProcessExecutionSources,
    ProcessFilesystemScope, ProcessIntent, ProcessNetworkPolicy, ProcessOutput,
    ProcessSandboxLevel, ProcessStdin, ProcessTermination,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectId, EffectOutcome, ModelAttemptId, ReviewComparisonMode, SessionId,
    ToolCallId, ToolResultContent, ToolResultSensitivity, TurnId, WorkspaceId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::Arc,
    time::Duration,
};

const CAPTURE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeScope {
    Worktree,
    Staged,
    Base(String),
    Commit(String),
    Branch {
        head: String,
        base: String,
        comparison: ReviewComparisonMode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedBranchComparison {
    pub(crate) head: String,
    pub(crate) base_ref_commit: String,
    pub(crate) baseline: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeFile {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeListing {
    pub workspace_id: WorkspaceId,
    pub scope: ChangeScope,
    pub base_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<String>,
    pub files: Vec<ChangeFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangePatch {
    pub text: String,
    pub omitted_bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManagedHistoryEntry {
    pub mutation_id: String,
    pub workspace_id: WorkspaceId,
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub operation: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<ChangePatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// Return durable mutation history for one Workspace ID and canonical
/// Workspace-relative path. The reader is bound to the selected Session's CAS.
pub fn managed_mutation_history(
    projection: &SessionState,
    workspace_id: &WorkspaceId,
    path: &str,
    mut read_blob: impl FnMut(&CasBlobReferenceV1) -> Result<Vec<u8>, String>,
) -> io::Result<Vec<ManagedHistoryEntry>> {
    let path = WorkspaceRelativePathV1::new(path.to_owned())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    Ok(projection
        .managed_mutation_states()
        .filter(|(record, _, _)| {
            record.workspace_id() == workspace_id
                && (record.relative_target() == &path || record.move_destination() == Some(&path))
        })
        .map(|(record, status, settlement)| {
            let binding = record.tool_intent();
            let diff = managed_mutation_diff(
                record.operation(),
                record.relative_target().as_str(),
                record.backup(),
                record.proposed(),
                &mut read_blob,
            );
            let (patch, unavailable_reason) = match diff {
                Ok(lines) => (
                    Some(ChangePatch {
                        text: format!("{}\n", lines.join("\n")),
                        omitted_bytes: 0,
                    }),
                    None,
                ),
                Err(reason) => (None, Some(reason)),
            };
            ManagedHistoryEntry {
                mutation_id: record.mutation_id().as_str().to_owned(),
                workspace_id: record.workspace_id().clone(),
                turn_id: binding.turn_id().clone(),
                attempt_id: binding.attempt_id().clone(),
                tool_call_id: binding.tool_call_id().clone(),
                path: record.relative_target().as_str().to_owned(),
                destination: record
                    .move_destination()
                    .map(|destination| destination.as_str().to_owned()),
                operation: record.operation().as_str().to_owned(),
                status: crate::view::managed_mutation_status_label(status).to_owned(),
                settlement: settlement
                    .map(crate::view::managed_mutation_settlement_label)
                    .map(str::to_owned),
                patch,
                unavailable_reason,
            }
        })
        .collect())
}

pub(crate) fn managed_mutation_diff(
    operation: ManagedMutationOperation,
    path: &str,
    backup: Option<&CasBlobReferenceV1>,
    proposed: Option<&CasBlobReferenceV1>,
    mut read_blob: impl FnMut(&CasBlobReferenceV1) -> Result<Vec<u8>, String>,
) -> Result<Vec<String>, String> {
    if operation == ManagedMutationOperation::Move {
        return Ok(vec![
            "atomic rename; file content and mode are preserved".to_owned(),
        ]);
    }
    let old = match operation {
        ManagedMutationOperation::Create => Ok(String::new()),
        ManagedMutationOperation::Replace | ManagedMutationOperation::Delete => read_managed_text(
            &mut read_blob,
            backup.expect("replace/delete records have a backup"),
            "backup",
        ),
        ManagedMutationOperation::Move => unreachable!("move was handled above"),
    }?;
    let new = match operation {
        ManagedMutationOperation::Create | ManagedMutationOperation::Replace => read_managed_text(
            &mut read_blob,
            proposed.expect("create/replace records have proposed content"),
            "proposal",
        ),
        ManagedMutationOperation::Delete => Ok(String::new()),
        ManagedMutationOperation::Move => unreachable!("move was handled above"),
    }?;
    Ok(changed_region(path, operation, old.as_str(), new.as_str()))
}

fn read_managed_text(
    read_blob: &mut impl FnMut(&CasBlobReferenceV1) -> Result<Vec<u8>, String>,
    reference: &CasBlobReferenceV1,
    role: &str,
) -> Result<String, String> {
    if reference.sensitivity() == CasSensitivity::Sensitive {
        return Err(format!("{role} content is Sensitive"));
    }
    let bytes = read_blob(reference).map_err(|error| format!("{role} CAS read failed: {error}"))?;
    if bytes.contains(&0) {
        return Err(format!("{role} content is binary"));
    }
    String::from_utf8(bytes).map_err(|_| format!("{role} content is binary"))
}

pub(crate) fn pending_integration_diff(
    runtime: &crate::SessionRuntime,
    call: &codepursuit_core::ToolCallState,
) -> Option<Vec<String>> {
    if call.proposal().name() != crate::coding_child::CODING_INTEGRATE_OPERATION {
        return None;
    }
    let approval = call.approval()?;
    let unavailable =
        |reason: &str| Some(vec![format!("Integration preview unavailable: {reason}")]);
    let preview =
        match runtime.pending_managed_preview(approval.approval_id(), approval.intent_digest()) {
            Ok(Some(preview)) => preview,
            Ok(None) => return unavailable("approval is no longer pending"),
            Err(error) => return unavailable(&error.to_string()),
        };
    let (Some(before), Some(after)) = (&preview.before_text, &preview.after_text) else {
        return unavailable(match preview.reason.as_deref() {
            Some("base_changed") => "the parent file or coding result changed. Review both again.",
            Some("too_large") => "the file is too large",
            Some("binary") => "the file contains binary data",
            Some("sensitive") => "the file contains sensitive data",
            _ => "no text preview",
        });
    };
    let operation = match preview.operation.as_str() {
        "create" => ManagedMutationOperation::Create,
        "replace" => ManagedMutationOperation::Replace,
        "delete" => ManagedMutationOperation::Delete,
        _ => return unavailable("unsupported operation"),
    };
    let mut lines = vec![format!(
        "Integrate · {} {}",
        operation.as_str(),
        preview.path
    )];
    if let Some(mode) = preview.proposed.as_ref().and_then(|meta| meta.permissions) {
        lines.push(format!("Permissions after integration: {mode:04o}"));
    }
    lines.extend(changed_region(&preview.path, operation, before, after));
    Some(lines)
}

fn changed_region(
    path: &str,
    operation: ManagedMutationOperation,
    old: &str,
    new: &str,
) -> Vec<String> {
    let old_name = if operation == ManagedMutationOperation::Create {
        "/dev/null".to_owned()
    } else {
        format!("a/{path}")
    };
    let new_name = if operation == ManagedMutationOperation::Delete {
        "/dev/null".to_owned()
    } else {
        format!("b/{path}")
    };
    let rendered = TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&old_name, &new_name)
        .to_string();
    if rendered.is_empty() {
        vec!["no content change".to_owned()]
    } else {
        rendered.lines().map(str::to_owned).collect()
    }
}

pub fn write_managed_history(
    diagnostics: &mut dyn io::Write,
    session_id: &str,
    workspace_id: &WorkspaceId,
    path: &str,
    history: &[ManagedHistoryEntry],
    verifications: &[RecordedVerification],
) -> io::Result<()> {
    use crate::terminal_text::terminal_text;

    writeln!(diagnostics, "Session: {}", terminal_text(session_id))?;
    writeln!(
        diagnostics,
        "Workspace ID: {}",
        terminal_text(workspace_id.as_str())
    )?;
    writeln!(diagnostics, "Managed history: {}", terminal_text(path))?;
    writeln!(
        diagnostics,
        "Durable backup/proposal history; this does not describe the current Workspace."
    )?;
    if history.is_empty() {
        writeln!(
            diagnostics,
            "No recorded managed mutation for {} in this Session.",
            terminal_text(path)
        )?;
    } else {
        for (index, entry) in history.iter().enumerate() {
            writeln!(
                diagnostics,
                "Record {}/{} · {} {}",
                index + 1,
                history.len(),
                terminal_text(&entry.operation),
                terminal_text(&entry.path)
            )?;
            writeln!(
                diagnostics,
                "  mutation: {}",
                terminal_text(&entry.mutation_id)
            )?;
            writeln!(
                diagnostics,
                "  turn: {}",
                terminal_text(entry.turn_id.as_str())
            )?;
            writeln!(
                diagnostics,
                "  attempt: {}",
                terminal_text(entry.attempt_id.as_str())
            )?;
            writeln!(
                diagnostics,
                "  tool call: {}",
                terminal_text(entry.tool_call_id.as_str())
            )?;
            if let Some(destination) = &entry.destination {
                writeln!(diagnostics, "  destination: {}", terminal_text(destination))?;
            }
            writeln!(diagnostics, "  status: {}", terminal_text(&entry.status))?;
            if let Some(settlement) = &entry.settlement {
                writeln!(diagnostics, "  settlement: {}", terminal_text(settlement))?;
            }
            if let Some(patch) = &entry.patch {
                for line in patch.text.lines() {
                    writeln!(diagnostics, "  {}", terminal_text(line))?;
                }
            } else if let Some(reason) = &entry.unavailable_reason {
                writeln!(diagnostics, "  diff unavailable: {}", terminal_text(reason))?;
            }
        }
    }
    writeln!(
        diagnostics,
        "Verification history (recorded results; rerun checks after editing files):"
    )?;
    write_verification_history_rows(diagnostics, verifications)?;
    Ok(())
}

pub fn list_workspace_changes(
    workspace: &ManagedWorkspace,
    scope: &ChangeScope,
    cancellation: &ProcessCancellation,
) -> io::Result<ChangeListing> {
    let (base_commit, head_commit, base_ref_commit) = match scope {
        ChangeScope::Base(base) => (
            Some(resolve_commit(workspace, base, false, cancellation)?),
            None,
            None,
        ),
        ChangeScope::Commit(revision) => {
            let head = resolve_commit(workspace, revision, true, cancellation)?;
            let parent = first_commit_parent(workspace, &head, cancellation)?;
            (parent, Some(head), None)
        }
        ChangeScope::Branch {
            head,
            base,
            comparison,
        } => {
            let resolved =
                resolve_branch_comparison(workspace, head, base, *comparison, cancellation)?;
            (
                Some(resolved.baseline),
                Some(resolved.head),
                Some(resolved.base_ref_commit),
            )
        }
        ChangeScope::Worktree | ChangeScope::Staged => (None, None, None),
    };
    let mut listing = ChangeListing {
        workspace_id: workspace.binding().workspace_id().clone(),
        scope: scope.clone(),
        base_commit,
        base_ref_commit,
        head_commit,
        files: Vec::new(),
    };
    let mut arguments = diff_arguments(&listing)?;
    arguments.extend(["--name-status".into(), "-z".into(), "--".into()]);
    let output = git(workspace, arguments, cancellation)?;
    let mut files: BTreeMap<String, String> = parse_names(complete_output(&output)?)?
        .into_iter()
        .map(|file| (file.path, file.status))
        .collect();
    if matches!(scope, ChangeScope::Worktree | ChangeScope::Base(_)) {
        let output = git(
            workspace,
            vec![
                "ls-files".into(),
                "--others".into(),
                "--exclude-standard".into(),
                "-z".into(),
                "--".into(),
            ],
            cancellation,
        )?;
        for path in complete_output(&output)?.split_terminator('\0') {
            // A path removed since the base can exist again as an untracked
            // file. Keep both facts under one selectable path.
            files
                .entry(path.to_owned())
                .and_modify(|status| status.push_str("+??"))
                .or_insert_with(|| "??".to_owned());
        }
    }
    listing.files = files
        .into_iter()
        .map(|(path, status)| ChangeFile { path, status })
        .collect();
    Ok(listing)
}

/// Resolve branch endpoints without listing changes or reading patches.
pub(crate) fn resolve_branch_comparison(
    workspace: &ManagedWorkspace,
    head: &str,
    base: &str,
    comparison: ReviewComparisonMode,
    cancellation: &ProcessCancellation,
) -> io::Result<ResolvedBranchComparison> {
    let resolve_ref = |role: &str, reference: &str| {
        resolve_commit(workspace, reference, true, cancellation).map_err(|error| {
            if cancellation.is_cancelled()
                || matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
                )
            {
                error
            } else {
                io::Error::new(
                    error.kind(),
                    format!("failed to resolve {role} reference {reference:?}: {error}"),
                )
            }
        })
    };
    let base_ref_commit = resolve_ref("base", base)?;
    let head = resolve_ref("head", head)?;
    let baseline = match comparison {
        ReviewComparisonMode::Exact => base_ref_commit.clone(),
        ReviewComparisonMode::MergeBase => {
            unique_merge_base(workspace, &base_ref_commit, &head, cancellation)?
        }
    };
    Ok(ResolvedBranchComparison {
        head,
        base_ref_commit,
        baseline,
    })
}

pub fn read_workspace_change(
    workspace: &ManagedWorkspace,
    listing: &ChangeListing,
    file: &ChangeFile,
    cancellation: &ProcessCancellation,
) -> io::Result<ChangePatch> {
    if listing.workspace_id != *workspace.binding().workspace_id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "change listing belongs to a different Workspace ID",
        ));
    }
    let path = WorkspaceRelativePathV1::new(file.path.clone())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if cancellation.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "change inspection cancelled",
        ));
    }
    let untracked = !matches!(
        listing.scope,
        ChangeScope::Commit(_) | ChangeScope::Branch { .. }
    ) && file.status.ends_with("??");
    let mut patch = if untracked && file.status == "??" {
        ChangePatch {
            text: String::new(),
            omitted_bytes: 0,
        }
    } else {
        let mut arguments = diff_arguments(listing)?;
        arguments.extend(["--".into(), path.as_str().to_owned()]);
        let output = git(workspace, arguments, cancellation)?;
        render_git_patch(&output)
    };
    if untracked {
        let input = workspace
            .read_bounded(&path, CAPTURE_BYTES)
            .map_err(io::Error::other)?;
        if input.was_truncated() {
            return Err(io::Error::other(format!(
                "untracked file exceeds the {CAPTURE_BYTES}-byte preview limit; open it in your editor"
            )));
        }
        let text = match std::str::from_utf8(input.bytes()) {
            Ok("") => "New empty file\n".to_owned(),
            Ok(text) if !text.contains('\0') => similar::TextDiff::from_lines("", text)
                .unified_diff()
                .header("/dev/null", &format!("b/{}", file.path))
                .to_string(),
            _ => "Binary file; contents are not displayed".to_owned(),
        };
        patch.text.push_str(&text);
    }
    Ok(patch)
}

fn render_git_patch(output: &ProcessOutput) -> ChangePatch {
    let mut text = String::new();
    for (stream, end) in [
        ("stdout", output.stdout_capture_end()),
        ("stderr", output.stderr_capture_end()),
    ] {
        if !matches!(end, ProcessCaptureEnd::Eof) {
            text.push_str(&format!(
                "Git {stream} output incomplete (capture ended: {})\n",
                end.as_str()
            ));
        }
    }
    text.push_str(&crate::tools::render_captured_stream(output.stdout()));
    ChangePatch {
        text,
        omitted_bytes: output.stdout().omitted_bytes(),
    }
}

fn resolve_commit(
    workspace: &ManagedWorkspace,
    revision: &str,
    original_objects: bool,
    cancellation: &ProcessCancellation,
) -> io::Result<String> {
    let mut arguments = Vec::new();
    if original_objects {
        arguments.push("--no-replace-objects".into());
    }
    arguments.extend([
        "rev-parse".into(),
        "--verify".into(),
        "--end-of-options".into(),
        format!("{revision}^{{commit}}"),
    ]);
    let output = git(workspace, arguments, cancellation)?;
    Ok(complete_output(&output)?.trim_end().to_owned())
}

fn first_commit_parent(
    workspace: &ManagedWorkspace,
    head: &str,
    cancellation: &ProcessCancellation,
) -> io::Result<Option<String>> {
    let output = git(
        workspace,
        vec![
            "--no-replace-objects".into(),
            "cat-file".into(),
            "commit".into(),
            head.into(),
        ],
        cancellation,
    )?;
    require_stdout_eof(&output)?;

    // The raw object, unlike Git's revision walk, retains its real parents
    // even when the commit is marked shallow or has a graft. Only its first
    // two header lines are needed, so a large commit message can be omitted.
    let bytes = output.stdout().head_bytes();
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid Git commit header");
    let tree_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(invalid)?;
    if !bytes[..tree_end].starts_with(b"tree ") {
        return Err(invalid());
    }
    let rest = &bytes[tree_end + 1..];
    if let Some(parent) = rest.strip_prefix(b"parent ") {
        let end = parent
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(invalid)?;
        Ok(Some(
            std::str::from_utf8(&parent[..end])
                .map_err(|_| invalid())?
                .to_owned(),
        ))
    } else if rest.len() >= b"parent ".len() || rest.contains(&b'\n') {
        Ok(None)
    } else {
        Err(invalid())
    }
}

fn unique_merge_base(
    workspace: &ManagedWorkspace,
    base: &str,
    head: &str,
    cancellation: &ProcessCancellation,
) -> io::Result<String> {
    let output = run_git(
        workspace,
        vec![
            "--no-replace-objects".into(),
            "merge-base".into(),
            "--all".into(),
            "--".into(),
            base.into(),
            head.into(),
        ],
        cancellation,
    )?;
    match git_commit_query_result(&output, true) {
        Ok(ancestor) => Ok(ancestor.to_owned()),
        Err(GitCommitQueryError::GitFailed) => Err(git_process_error(&output)),
        Err(GitCommitQueryError::IncompleteOutput) => Err(io::Error::other(format!(
            "Git merge-base output incomplete (stdout: {}, truncated: {}; stderr: {}, truncated: {})",
            output.stdout_capture_end().as_str(),
            output.stdout().was_truncated(),
            output.stderr_capture_end().as_str(),
            output.stderr().was_truncated(),
        ))),
        Err(GitCommitQueryError::InvalidOutput) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git merge-base returned invalid output",
        )),
        Err(GitCommitQueryError::NoCommonAncestor) => {
            Err(io::Error::other("Git merge-base found no common ancestor"))
        }
        Err(GitCommitQueryError::MultipleCommonAncestors(count)) => Err(io::Error::other(format!(
            "Git merge-base found multiple best common ancestors ({count})"
        ))),
    }
}

fn diff_arguments(listing: &ChangeListing) -> io::Result<Vec<String>> {
    let mut arguments = Vec::new();
    let mut endpoints = Vec::new();
    match &listing.scope {
        ChangeScope::Staged => endpoints.push("--cached".to_owned()),
        ChangeScope::Base(_) => endpoints.push(
            listing
                .base_commit
                .as_ref()
                .expect("base listings resolve their commit")
                .clone(),
        ),
        ChangeScope::Commit(_) | ChangeScope::Branch { .. } => {
            let head = listing.head_commit.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "commit listing has no pinned head",
                )
            })?;
            if !full_oid(head)
                || listing
                    .base_commit
                    .as_ref()
                    .is_some_and(|base| base.len() != head.len() || !full_oid(base))
                || matches!(listing.scope, ChangeScope::Branch { .. })
                    && listing.base_commit.is_none()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "committed listing must use full object IDs for its endpoints",
                ));
            }
            arguments.push("--no-replace-objects".into());
            arguments.push(format!("--attr-source={head}"));
            endpoints.push(
                listing
                    .base_commit
                    .as_deref()
                    .unwrap_or_else(|| empty_tree_oid(head))
                    .to_owned(),
            );
            endpoints.push(head.clone());
        }
        ChangeScope::Worktree => {}
    }
    arguments.extend(
        [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=dirty",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    arguments.extend(endpoints);
    Ok(arguments)
}

fn git(
    workspace: &ManagedWorkspace,
    arguments: Vec<String>,
    cancellation: &ProcessCancellation,
) -> io::Result<ProcessOutput> {
    let output = run_git(workspace, arguments, cancellation)?;
    if matches!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    ) {
        Ok(output)
    } else {
        Err(git_process_error(&output))
    }
}

fn run_git(
    workspace: &ManagedWorkspace,
    arguments: Vec<String>,
    cancellation: &ProcessCancellation,
) -> io::Result<ProcessOutput> {
    run_git_bounded(workspace, arguments, cancellation, CAPTURE_BYTES)
}

pub(crate) fn review_patch(
    workspace: &ManagedWorkspace,
    arguments: Vec<String>,
    cancellation: &ProcessCancellation,
) -> io::Result<ProcessOutput> {
    let output = run_git_bounded(workspace, arguments, cancellation, 8 * 1024 * 1024)?;
    if !matches!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    ) {
        return Err(git_process_error(&output));
    }
    require_stdout_eof(&output)?;
    if output.stdout().was_truncated() {
        return Err(io::Error::other(
            "Review patch with file boundaries exceeds 8 MiB. Narrow the selection with --path.",
        ));
    }
    Ok(output)
}

fn run_git_bounded(
    workspace: &ManagedWorkspace,
    arguments: Vec<String>,
    cancellation: &ProcessCancellation,
    capture_limit_bytes: usize,
) -> io::Result<ProcessOutput> {
    let mut argv: Vec<String> = [
        "/usr/bin/git",
        "--no-pager",
        "--no-optional-locks",
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    argv.extend(arguments);
    let roots = [workspace];
    let sources = ProcessExecutionSources::new(&roots, &[], workspace.binding().workspace_id());
    workspace
        .execute_process_with_sources(
            &ProcessIntent {
                intent_digest: IntentDigest::new("workspace-changes-read-only")
                    .expect("local inspection identity is nonempty"),
                argv,
                cwd: None,
                environment: BTreeMap::new(),
                stdin: ProcessStdin::Null,
                capture_limit_bytes,
                timeout: Duration::from_secs(30),
                requested_network: ProcessNetworkPolicy::Denied,
                requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
            },
            ProcessSandboxLevel::Strong,
            cancellation,
            &sources,
            |_| {},
        )
        .map_err(io::Error::other)
}

fn git_process_error(output: &ProcessOutput) -> io::Error {
    match output.termination() {
        ProcessTermination::Cancelled => {
            io::Error::new(io::ErrorKind::Interrupted, "change inspection cancelled")
        }
        ProcessTermination::TimedOut => io::Error::new(
            io::ErrorKind::TimedOut,
            "Git change inspection timed out after 30 seconds",
        ),
        ProcessTermination::Exited { code } => io::Error::other(format!(
            "Git inspection failed (exit {code:?}): {}",
            crate::tools::render_captured_stream(output.stderr()).trim_end(),
        )),
    }
}

fn complete_output(output: &ProcessOutput) -> io::Result<&str> {
    require_stdout_eof(output)?;
    if output.stdout().was_truncated() {
        return Err(io::Error::other(
            "change list exceeds the 256 KiB limit; inspect this large change set with Git",
        ));
    }
    std::str::from_utf8(output.stdout().bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "change list contains a non-UTF-8 filename; inspect it with Git",
        )
    })
}

fn require_stdout_eof(output: &ProcessOutput) -> io::Result<()> {
    if !matches!(output.stdout_capture_end(), ProcessCaptureEnd::Eof) {
        return Err(io::Error::other(format!(
            "Git output incomplete: stdout capture ended with {}",
            output.stdout_capture_end().as_str()
        )));
    }
    Ok(())
}

fn parse_names(output: &str) -> io::Result<Vec<ChangeFile>> {
    let mut fields = output.split_terminator('\0');
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let path = fields.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Git returned an incomplete change name record",
            )
        })?;
        files.push(ChangeFile {
            path: path.to_owned(),
            status: status.to_owned(),
        });
    }
    Ok(files)
}

// Foreground history has only the display string. Read the original argv from the
// verification intent so one argument containing a space never matches two.
#[derive(serde::Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct VerificationCommand {
    pub(crate) argv: Vec<String>,
    // Each root is mounted by ID. Its position in the request has no effect on cwd.
    pub(crate) workspace_ids: std::collections::BTreeSet<String>,
    pub(crate) cwd_workspace_id: WorkspaceId,
    pub(crate) cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordedVerification {
    pub turn_id: TurnId,
    pub tool_call_id: ToolCallId,
    pub command: String,
    pub conclusion: String,
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    pub workspace_ids: Option<Vec<WorkspaceId>>,
    pub cwd_workspace_id: Option<WorkspaceId>,
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subsequent_edit: Option<RecordedVerificationEdit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncertain_edit: Option<RecordedVerificationEdit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<RecordedBackgroundVerification>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_baseline: Option<RecordedVerificationFileBaseline>,
}

/// Files explicitly selected for one verification and their recorded observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedVerificationFileBaseline {
    pub session_id: SessionId,
    pub attempt_id: ModelAttemptId,
    pub effect_id: EffectId,
    pub files: Vec<RecordedVerificationFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation_issue: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedVerificationFile {
    pub workspace_id: WorkspaceId,
    pub path: String,
    pub before: Option<VerificationFileObservation>,
    pub after: Option<VerificationFileObservation>,
}

impl RecordedVerificationFile {
    pub(crate) fn before_vs_after(&self) -> VerificationFileVersionRelation {
        file_version_relation(self.before.as_ref(), self.after.as_ref())
    }
}

/// An observed file version, or the actual reason an observation failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VerificationFileObservation {
    ReadVersion { read_version: String },
    Error { error: String },
}

impl VerificationFileObservation {
    fn read_version(&self) -> Option<&str> {
        match self {
            Self::ReadVersion { read_version } => Some(read_version),
            Self::Error { .. } => None,
        }
    }
}

/// Relations between observed snapshots, independent of the check's conclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationFileVersionRelation {
    Same,
    Different,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerificationFileComparisonEntry {
    pub workspace_id: WorkspaceId,
    pub path: String,
    pub before_vs_after: VerificationFileVersionRelation,
    pub current: VerificationFileObservation,
    pub current_vs_after: VerificationFileVersionRelation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VerificationFileComparison {
    NoBaseline,
    Compared {
        files: Vec<VerificationFileComparisonEntry>,
    },
}

fn file_version_relation(
    first: Option<&VerificationFileObservation>,
    second: Option<&VerificationFileObservation>,
) -> VerificationFileVersionRelation {
    match (
        first.and_then(VerificationFileObservation::read_version),
        second.and_then(VerificationFileObservation::read_version),
    ) {
        (Some(first), Some(second)) if first == second => VerificationFileVersionRelation::Same,
        (Some(_), Some(_)) => VerificationFileVersionRelation::Different,
        _ => VerificationFileVersionRelation::Unavailable,
    }
}

/// Compare only this check's declared files, on explicit request.
///
/// The caller resolves each ID to its configured or live root. Every root is checked
/// against this Session's journal before reading. A matching token relates only the
/// two snapshots of that file; it does not establish what the command covered.
/// Cancellation is observed between files; an in-progress file read finishes first.
pub fn compare_verification_files(
    verification: &RecordedVerification,
    journal: &SqliteRuntimeJournal,
    mut open_workspace: impl FnMut(&WorkspaceId) -> Result<Arc<ManagedWorkspace>, String>,
    is_cancelled: impl Fn() -> bool,
) -> Result<VerificationFileComparison, String> {
    let Some(baseline) = &verification.file_baseline else {
        return Ok(VerificationFileComparison::NoBaseline);
    };
    if journal.projection().session_id() != &baseline.session_id {
        return Err("verification belongs to a different Session".to_owned());
    }

    let mut roots: HashMap<WorkspaceId, Result<Arc<ManagedWorkspace>, String>> = HashMap::new();
    let files = baseline
        .files
        .iter()
        .map(|file| {
            if is_cancelled() {
                return Err("verification file comparison cancelled".to_owned());
            }
            let root = roots.entry(file.workspace_id.clone()).or_insert_with(|| {
                let root = open_workspace(&file.workspace_id)?;
                if root.binding().workspace_id() != &file.workspace_id {
                    return Err("resolved Workspace ID does not match the declared root".to_owned());
                }
                journal
                    .verify_workspace_root_binding(root.binding())
                    .map_err(|error| format!("Workspace root binding: {error}"))?;
                Ok(root)
            });
            let current = root.as_ref().map_err(Clone::clone).and_then(|root| {
                let path = WorkspaceRelativePathV1::new(file.path.clone())
                    .map_err(|error| error.to_string())?;
                root.read_file_metadata(&path)
                    .map(|metadata| metadata.read_version().to_owned())
                    .map_err(|error| error.to_string())
            });
            let current = match current {
                Ok(read_version) => VerificationFileObservation::ReadVersion { read_version },
                Err(error) => VerificationFileObservation::Error { error },
            };
            Ok(VerificationFileComparisonEntry {
                workspace_id: file.workspace_id.clone(),
                path: file.path.clone(),
                before_vs_after: file.before_vs_after(),
                current_vs_after: file_version_relation(file.after.as_ref(), Some(&current)),
                current,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    if is_cancelled() {
        return Err("verification file comparison cancelled".to_owned());
    }
    Ok(VerificationFileComparison::Compared { files })
}

/// The original invocation and durable task identity of a background check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedBackgroundVerification {
    pub argv: Vec<String>,
    pub task_id: Option<String>,
    pub attempt_id: ModelAttemptId,
    pub effect_id: EffectId,
    pub state: String,
}

/// A managed edit associated with a recorded check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedVerificationEdit {
    pub workspace_id: WorkspaceId,
    pub path: String,
    pub tool_call_id: ToolCallId,
}

impl RecordedVerificationEdit {
    pub(crate) fn label(&self) -> String {
        use crate::terminal_text::single_line_terminal_text;

        format!(
            "Edited after check: {}:{}",
            single_line_terminal_text(self.workspace_id.as_str()),
            single_line_terminal_text(&self.path)
        )
    }

    pub(crate) fn uncertain_label(&self) -> String {
        use crate::terminal_text::single_line_terminal_text;

        format!(
            "Possible managed edit may overlap or follow check: {}:{}",
            single_line_terminal_text(self.workspace_id.as_str()),
            single_line_terminal_text(&self.path)
        )
    }
}

#[derive(Deserialize)]
struct VerificationBaselineFileWire {
    workspace_id: WorkspaceId,
    path: String,
}

#[derive(Deserialize)]
struct VerificationFileVersionsWire {
    before: VerificationFileObservation,
    after: VerificationFileObservation,
}

fn recorded_verification_file_baseline(
    session_id: &SessionId,
    tool: &ToolView,
    arguments: &serde_json::Value,
    terminal: Option<&ConfirmedTaskResult>,
) -> Option<RecordedVerificationFileBaseline> {
    if !crate::tool_output::is_process(tool) || tool.operation != crate::VERIFICATION_RUN_OPERATION
    {
        return None;
    }
    let declared = arguments.get("baseline_files")?.as_array()?;
    if declared.is_empty() {
        return None;
    }
    let declared: Vec<VerificationBaselineFileWire> =
        serde_json::from_value(declared.clone().into())
            .expect("canonical verification baseline files are valid");
    let effect_id = &tool.effects.first()?.effect_id;
    let (versions, unavailable_reason) = if arguments
        .get("background")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        match terminal {
            Some(result) => (result.details.get("file_versions").cloned(), None),
            _ => (
                None,
                Some("background task has no confirmed terminal observations".to_owned()),
            ),
        }
    } else {
        let (result, unavailable_reason) = match &tool.outcome {
            Some(CanonicalToolOutcome::Effect(effect))
                if effect.effect_id == *effect_id
                    && effect.outcome != EffectOutcome::OutcomeUnknown =>
            {
                (effect_result_json(tool), None)
            }
            Some(CanonicalToolOutcome::Effect(effect)) if effect.effect_id != *effect_id => (
                None,
                Some("recorded result belongs to a different effect".to_owned()),
            ),
            Some(CanonicalToolOutcome::Effect(_)) => (
                None,
                Some(
                    "verification outcome is unknown; file observations are unconfirmed".to_owned(),
                ),
            ),
            _ => (None, Some("verification effect has not settled".to_owned())),
        };
        // Preflight failures never observed the files around a started process.
        let versions = result
            .filter(|result| {
                result.get("basis").and_then(serde_json::Value::as_str) == Some("exit_status")
            })
            .and_then(|result| result.get("file_versions").cloned());
        (versions, unavailable_reason)
    };
    let (versions, observation_issue) = match versions {
        Some(value) => match serde_json::from_value::<Vec<VerificationFileVersionsWire>>(value) {
            Ok(versions) if versions.len() == declared.len() => (Some(versions), None),
            _ => (
                None,
                Some("recorded file versions do not match the declared baseline".to_owned()),
            ),
        },
        None => (
            None,
            Some(
                unavailable_reason
                    .unwrap_or_else(|| "file versions were not recorded for this check".to_owned()),
            ),
        ),
    };
    let mut versions = versions.unwrap_or_default().into_iter();
    let files = declared
        .into_iter()
        .map(|file| {
            let observed = versions.next();
            let (before, after) = observed.map_or((None, None), |observed| {
                (Some(observed.before), Some(observed.after))
            });
            RecordedVerificationFile {
                workspace_id: file.workspace_id,
                path: file.path,
                before,
                after,
            }
        })
        .collect();
    Some(RecordedVerificationFileBaseline {
        session_id: session_id.clone(),
        attempt_id: tool.attempt_id.clone(),
        effect_id: effect_id.clone(),
        files,
        observation_issue,
    })
}

fn recorded_verification_location(
    arguments: &serde_json::Value,
) -> (
    Option<Vec<WorkspaceId>>,
    Option<WorkspaceId>,
    Option<String>,
) {
    let workspace_ids = arguments
        .get("workspace_ids")
        .and_then(serde_json::Value::as_array)
        .map(|workspace_ids| {
            workspace_ids
                .iter()
                .map(|workspace_id| {
                    WorkspaceId::new(
                        workspace_id
                            .as_str()
                            .expect("canonical verification Workspace IDs are strings")
                            .to_owned(),
                    )
                    .expect("canonical verification Workspace IDs are valid")
                })
                .collect()
        });
    let cwd_workspace_id = arguments
        .get("cwd_workspace_id")
        .and_then(serde_json::Value::as_str)
        .map(|workspace_id| {
            WorkspaceId::new(workspace_id.to_owned())
                .expect("canonical verification cwd Workspace ID is valid")
        });
    let cwd = arguments.get("cwd").and_then(|cwd| {
        if cwd.is_null() {
            Some(".".to_owned())
        } else {
            cwd.as_str().map(str::to_owned)
        }
    });
    (workspace_ids, cwd_workspace_id, cwd)
}

pub(crate) fn verification_location_labels(
    verification: &RecordedVerification,
) -> (String, String) {
    use crate::terminal_text::terminal_text;

    let workspace_ids = verification.workspace_ids.as_ref().map_or_else(
        || "unknown".to_owned(),
        |workspace_ids| {
            workspace_ids
                .iter()
                .map(|workspace_id| terminal_text(workspace_id.as_str()).into_owned())
                .collect::<Vec<_>>()
                .join(",")
        },
    );
    let cwd_workspace_id = verification.cwd_workspace_id.as_ref().map_or_else(
        || "unknown".to_owned(),
        |id| terminal_text(id.as_str()).into_owned(),
    );
    let cwd = verification.cwd.as_deref().map_or_else(
        || "unknown".to_owned(),
        |cwd| terminal_text(cwd).into_owned(),
    );
    (
        format!("visible roots=[{workspace_ids}]"),
        format!("cwd_workspace_id={cwd_workspace_id} cwd={cwd}"),
    )
}

pub(crate) fn write_verification_history_rows(
    diagnostics: &mut dyn io::Write,
    verifications: &[RecordedVerification],
) -> io::Result<()> {
    use crate::terminal_text::terminal_text;

    if verifications.is_empty() {
        writeln!(diagnostics, "  none")?;
    } else {
        for verification in verifications {
            let exit_code = verification
                .exit_code
                .map_or_else(|| "?".to_owned(), |code| code.to_string());
            let (visible_roots, cwd) = verification_location_labels(verification);
            writeln!(
                diagnostics,
                "  {} · {} · exit {}{} · {} · {}",
                terminal_text(&verification.conclusion),
                terminal_text(&verification.command),
                exit_code,
                verification.elapsed_label(),
                visible_roots,
                cwd,
            )?;
            if let Some(background) = &verification.background {
                writeln!(
                    diagnostics,
                    "    background task={} · state={} · attempt={} · effect={}",
                    background.task_id.as_deref().map_or_else(
                        || "not created".into(),
                        crate::terminal_text::single_line_terminal_text,
                    ),
                    terminal_text(&background.state),
                    terminal_text(background.attempt_id.as_str()),
                    terminal_text(background.effect_id.as_str()),
                )?;
            }
            if let Some(edit) = &verification.subsequent_edit {
                writeln!(diagnostics, "    {}", edit.label())?;
            }
            if let Some(edit) = &verification.uncertain_edit {
                writeln!(diagnostics, "    {}", edit.uncertain_label())?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct IndexedManagedEdit<'a> {
    ledger_index: u64,
    updated_at: u64,
    prefix_max_updated_at: u64,
    path: &'a str,
    tool_call_id: &'a ToolCallId,
}

#[derive(Default)]
struct WorkspaceEditIndex<'a> {
    applied: Vec<IndexedManagedEdit<'a>>,
    latest_by_path: HashMap<&'a str, IndexedManagedEdit<'a>>,
    unresolved: Vec<IndexedManagedEdit<'a>>,
    possible: Vec<IndexedManagedEdit<'a>>,
}

impl<'a> WorkspaceEditIndex<'a> {
    fn push(&mut self, mut edit: IndexedManagedEdit<'a>, state: ToolViewState) {
        edit.prefix_max_updated_at = self.possible.last().map_or(edit.updated_at, |previous| {
            previous.prefix_max_updated_at.max(edit.updated_at)
        });
        // A pending or late-settling edit can outlast a later edit of the same path.
        let latest = self.latest_by_path.entry(edit.path).or_insert(edit);
        if edit.updated_at > latest.updated_at {
            *latest = edit;
        }
        if state == ToolViewState::Succeeded {
            self.applied.push(edit);
        } else {
            self.unresolved.push(edit);
        }
        self.possible.push(edit);
    }

    fn applied_after(&self, position: u64) -> Option<&IndexedManagedEdit<'a>> {
        let index = self
            .applied
            .partition_point(|edit| edit.ledger_index <= position);
        self.applied.get(index)
    }

    fn uncertain_after_request(
        &self,
        request: u64,
        observed_terminal: Option<u64>,
    ) -> Option<&IndexedManagedEdit<'a>> {
        // An edit which began before the request but settled afterwards can
        // overlap the check. Prefix maxima find it without rescanning history.
        let before_request = self
            .possible
            .partition_point(|edit| edit.ledger_index <= request);
        let crossing = self.possible[..before_request]
            .partition_point(|edit| edit.prefix_max_updated_at <= request);
        let crossing = (crossing < before_request).then(|| &self.possible[crossing]);
        let applied = self.applied_after(request).filter(|edit| {
            observed_terminal.is_none_or(|observation| edit.ledger_index <= observation)
        });
        let unresolved = self
            .unresolved
            .partition_point(|edit| edit.ledger_index <= request);
        [crossing, applied, self.unresolved.get(unresolved)]
            .into_iter()
            .flatten()
            .min_by_key(|edit| edit.ledger_index)
    }
}

fn first_workspace_edit<'a>(
    workspace_ids: &'a [WorkspaceId],
    indexes: &'a HashMap<String, WorkspaceEditIndex<'a>>,
    select: impl Fn(&'a WorkspaceEditIndex<'a>) -> Option<&'a IndexedManagedEdit<'a>>,
) -> Option<RecordedVerificationEdit> {
    workspace_ids
        .iter()
        .filter_map(|workspace_id| {
            Some((workspace_id, select(indexes.get(workspace_id.as_str())?)?))
        })
        .min_by_key(|(_, edit)| edit.ledger_index)
        .map(|(workspace_id, edit)| RecordedVerificationEdit {
            workspace_id: workspace_id.clone(),
            path: edit.path.to_owned(),
            tool_call_id: edit.tool_call_id.clone(),
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfirmedTaskTerminal {
    Exited(Option<i64>),
    Cancelled,
    TimedOut,
}

impl RecordedVerification {
    pub(crate) fn elapsed_label(&self) -> String {
        self.elapsed_ms
            .map_or_else(String::new, |ms| format!(" · {ms} ms"))
    }
}

struct ConfirmedTaskResult {
    terminal: ConfirmedTaskTerminal,
    details: serde_json::Value,
}

fn confirmed_task_result(task: &BackgroundTaskView) -> Option<ConfirmedTaskResult> {
    let details = task
        .terminal_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .unwrap_or(serde_json::Value::Null);
    let terminal = match task.state.as_str() {
        "exited" => {
            let exit_code = details.get("exit_code")?;
            ConfirmedTaskTerminal::Exited(if exit_code.is_null() {
                None
            } else {
                Some(exit_code.as_i64()?)
            })
        }
        "cancelled" => ConfirmedTaskTerminal::Cancelled,
        "timed_out" => ConfirmedTaskTerminal::TimedOut,
        _ => return None,
    };
    Some(ConfirmedTaskResult { terminal, details })
}

fn effect_result_json(tool: &ToolView) -> Option<serde_json::Value> {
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
    serde_json::from_str(json).ok()
}

fn terminal_observation(
    tool: &ToolView,
    tasks_by_id: &HashMap<&str, &BackgroundTaskView>,
) -> Option<String> {
    if tool.principal_kind != ToolPrincipalKindView::Builtin
        || tool.principal_id != BUILTIN_TOOL_PRINCIPAL_ID_V1
        || !matches!(
            tool.operation.as_str(),
            crate::PROCESS_TASK_STATUS_OPERATION | crate::PROCESS_TASK_STOP_OPERATION
        )
    {
        return None;
    }
    if launch_outcome(tool) != Some(EffectOutcome::Applied) {
        return None;
    }
    let result = effect_result_json(tool)?;
    let task_id = result.get("task_id")?.as_str()?;
    let task = tasks_by_id.get(task_id)?;
    let terminal = confirmed_task_result(task)?.terminal;
    if result.get("state")?.as_str()? != task.state
        || (tool.operation == crate::PROCESS_TASK_STATUS_OPERATION
            && result.get("complete").and_then(serde_json::Value::as_bool) != Some(true))
    {
        return None;
    }
    let expected_exit = match terminal {
        ConfirmedTaskTerminal::Exited(code) => code,
        ConfirmedTaskTerminal::Cancelled | ConfirmedTaskTerminal::TimedOut => None,
    };
    if result.get("exit_code")? != &serde_json::json!(expected_exit) {
        return None;
    }
    Some(task_id.to_owned())
}

fn launch_outcome(tool: &ToolView) -> Option<EffectOutcome> {
    let CanonicalToolOutcome::Effect(effect) = tool.outcome.as_ref()? else {
        return None;
    };
    Some(effect.outcome)
}

fn launch_failed_without_task(value: &serde_json::Value) -> bool {
    value.get("termination").and_then(serde_json::Value::as_str) == Some("not_started")
        && value.get("task_id").is_none_or(serde_json::Value::is_null)
}

fn launch_failure_reason(value: &serde_json::Value) -> Option<String> {
    let error = value.get("error").and_then(serde_json::Value::as_str)?;
    Some(
        match value.get("detail").and_then(serde_json::Value::as_str) {
            Some(detail) => format!("{error}: {detail}"),
            None => error.to_owned(),
        },
    )
}

/// Recorded test results are historical evidence, not a claim about the current files.
pub fn recorded_verifications(view: &ProductView) -> Vec<RecordedVerification> {
    recorded_verification_calls(&verification_index(view))
        .map(|call| call.record)
        .collect()
}

pub(crate) struct RecordedVerificationCall<'a> {
    pub tool: &'a ToolView,
    pub record: RecordedVerification,
    pub requested_at: u64,
    pub latest_selected_edit: Option<(u64, &'a ToolCallId)>,
}

pub(crate) struct VerificationIndex<'a> {
    view: &'a ProductView,
    edits_by_workspace: HashMap<String, WorkspaceEditIndex<'a>>,
    tasks_by_launch: HashMap<(&'a str, &'a str), &'a BackgroundTaskView>,
    observations: HashMap<String, u64>,
}

impl<'a> VerificationIndex<'a> {
    pub(crate) fn latest_selected<'f>(
        &self,
        files: impl Iterator<Item = (&'f str, &'f str)>,
    ) -> Option<(u64, &'a ToolCallId)> {
        files
            .filter_map(|(workspace, path)| {
                let edit = self
                    .edits_by_workspace
                    .get(workspace)?
                    .latest_by_path
                    .get(path)?;
                Some((edit.updated_at, edit.tool_call_id))
            })
            .max_by_key(|(position, _)| *position)
    }
}

// Index once for the parent and all shared child checks in this Goal.
pub(crate) fn verification_index(view: &ProductView) -> VerificationIndex<'_> {
    let mut edits_by_workspace: HashMap<String, WorkspaceEditIndex<'_>> = HashMap::new();
    let tasks_by_launch: HashMap<_, _> = view
        .background_tasks
        .iter()
        .filter_map(|task| {
            let launch = task.launch.as_ref()?;
            Some((
                (launch.attempt_id.as_str(), launch.effect_id.as_str()),
                task,
            ))
        })
        .collect();
    let tasks_by_id: HashMap<_, _> = tasks_by_launch
        .values()
        .map(|task| (task.task_id.as_str(), *task))
        .collect();
    let mut observations: HashMap<String, u64> = HashMap::new();
    for item in &view.items {
        let ProductViewContent::Tool(tool) = &item.content else {
            continue;
        };
        if let Some(task_id) = terminal_observation(tool, &tasks_by_id) {
            observations
                .entry(task_id)
                .and_modify(|position| *position = (*position).min(item.updated_at))
                .or_insert(item.updated_at);
        }
        if tool.principal_kind != ToolPrincipalKindView::Builtin
            || !matches!(
                tool.principal_id.as_str(),
                BUILTIN_TOOL_PRINCIPAL_ID_V1 | LOCAL_REWIND_PRINCIPAL_ID
            )
            || tool.operation != MANAGED_MUTATION_OPERATION_NAME_V1
            || !matches!(
                tool.state,
                ToolViewState::Succeeded
                    | ToolViewState::Prepared
                    | ToolViewState::Running
                    | ToolViewState::OutcomeUnknown
            )
        {
            continue;
        }
        for resource in &tool.resources {
            let Some((workspace_id, path, access)) =
                crate::tools::parse_workspace_resource(resource)
            else {
                continue;
            };
            if matches!(
                access,
                "managed-write"
                    | "managed-delete"
                    | "managed-move-source"
                    | "managed-move-destination"
            ) {
                edits_by_workspace.entry(workspace_id).or_default().push(
                    IndexedManagedEdit {
                        ledger_index: item.ledger_index,
                        updated_at: if matches!(
                            tool.state,
                            ToolViewState::Prepared | ToolViewState::Running
                        ) {
                            u64::MAX
                        } else {
                            item.updated_at
                        },
                        prefix_max_updated_at: 0,
                        path,
                        tool_call_id: &tool.tool_call_id,
                    },
                    tool.state,
                );
            }
        }
    }
    VerificationIndex {
        view,
        edits_by_workspace,
        tasks_by_launch,
        observations,
    }
}

pub(crate) fn recorded_verification_calls<'a>(
    index: &VerificationIndex<'a>,
) -> impl DoubleEndedIterator<Item = RecordedVerificationCall<'a>> {
    let view = index.view;
    view.items
        .iter()
        // Carry the original call so reused call IDs across attempts stay distinct.
        .filter_map(move |item| {
            let ProductViewContent::Tool(tool) = &item.content else {
                return None;
            };
            let background = crate::tool_output::is_background_verification(tool);
            let summary = if background {
                None
            } else {
                Some(crate::tool_output::verification_summary(tool)?)
            };
            let arguments: serde_json::Value = serde_json::from_str(&tool.arguments)
                .expect("recorded builtin arguments are valid JSON");
            let command_key = if crate::tool_output::is_hook(tool) {
                "command"
            } else {
                "argv"
            };
            let argv = arguments[command_key]
                .as_array()
                .expect("verification argv is an array")
                .iter()
                .map(|argument| {
                    argument
                        .as_str()
                        .expect("argv values are strings")
                        .to_owned()
                })
                .collect::<Vec<_>>();
            let command = argv.join(" ");
            let (workspace_ids, cwd_workspace_id, cwd) = recorded_verification_location(&arguments);
            let task = if background {
                let effect_id = &tool.effects.first()?.effect_id;
                index.tasks_by_launch
                    .get(&(tool.attempt_id.as_str(), effect_id.as_str()))
                    .copied()
            } else {
                None
            };
            let result = task.and_then(confirmed_task_result);
            let elapsed_ms = if background {
                result
                    .as_ref()
                    .and_then(|r| r.details["elapsed_ms"].as_u64())
            } else {
                summary.as_ref().and_then(|s| s.elapsed_ms)
            };
            let (conclusion, exit_code, background, edit_lower_bound, uncertain_allowed) =
                if background {
                    let effect_id = &tool.effects.first()?.effect_id;
                    let outcome = launch_outcome(tool);
                    let launch_failure = (outcome == Some(EffectOutcome::Failed))
                        .then(|| effect_result_json(tool))
                        .flatten();
                    if task.is_none()
                        && !launch_failure
                            .as_ref()
                            .is_some_and(launch_failed_without_task)
                    {
                        return None;
                    }
                    let state = task.map_or("launch_failed", |task| task.state.as_str());
                    let terminal = result.as_ref().map(|r| r.terminal);
                    let exit_code = match terminal {
                        Some(ConfirmedTaskTerminal::Exited(code)) => code,
                        _ => None,
                    };
                    let conclusion = match (outcome, terminal, state) {
                        (
                            Some(EffectOutcome::Applied),
                            Some(ConfirmedTaskTerminal::Exited(Some(0))),
                            _,
                        ) => "passed".to_owned(),
                        (
                            Some(EffectOutcome::Applied),
                            Some(ConfirmedTaskTerminal::Exited(_)),
                            _,
                        ) => "failed".to_owned(),
                        (Some(EffectOutcome::OutcomeUnknown), _, _) => {
                            "no conclusion (launch outcome unknown)".to_owned()
                        }
                        (None, _, _) if state == "exited" => {
                            "no conclusion (launch not confirmed)".to_owned()
                        }
                        (Some(EffectOutcome::Applied), None, "exited") => {
                            "no conclusion (terminal details unavailable)".to_owned()
                        }
                        (_, _, "launch_failed" | "failed") => launch_failure
                            .as_ref()
                            .and_then(launch_failure_reason)
                            .map_or_else(
                                || "no conclusion (launch_failed)".to_owned(),
                                |reason| format!("no conclusion (launch_failed: {reason})"),
                            ),
                        (_, _, state) => format!("no conclusion ({state})"),
                    };
                    let observed = task
                        .and_then(|task| index.observations.get(&task.task_id).copied())
                        .filter(|position| *position > item.ledger_index);
                    let may_have_run = !matches!(
                        outcome,
                        Some(
                            EffectOutcome::Failed
                                | EffectOutcome::Cancelled
                                | EffectOutcome::TimedOut
                        )
                    );
                    let edit_lower_bound = if may_have_run { observed } else { None };
                    let background = RecordedBackgroundVerification {
                        argv,
                        task_id: task.map(|task| task.task_id.clone()),
                        attempt_id: tool.attempt_id.clone(),
                        effect_id: effect_id.clone(),
                        state: state.to_owned(),
                    };
                    (
                        conclusion,
                        exit_code,
                        Some(background),
                        edit_lower_bound,
                        may_have_run,
                    )
                } else {
                    let summary = summary.expect("foreground verification has a summary");
                    (
                        summary.conclusion,
                        summary.exit_code,
                        None,
                        Some(item.updated_at),
                        false,
                    )
                };
            let subsequent_edit = workspace_ids.as_ref().and_then(|workspace_ids| {
                first_workspace_edit(workspace_ids, &index.edits_by_workspace, |index| {
                    index.applied_after(edit_lower_bound?)
                })
            });
            let uncertain_edit = uncertain_allowed
                .then(|| {
                    workspace_ids.as_ref().and_then(|workspace_ids| {
                        first_workspace_edit(workspace_ids, &index.edits_by_workspace, |index| {
                            index.uncertain_after_request(item.ledger_index, edit_lower_bound)
                        })
                    })
                })
                .flatten();
            let file_baseline = recorded_verification_file_baseline(
                &view.session_id,
                tool,
                &arguments,
                result.as_ref(),
            );
            let latest_selected_edit = file_baseline.as_ref().and_then(|baseline| {
                index.latest_selected(baseline.files.iter().map(|file| {
                    (file.workspace_id.as_str(), file.path.as_str())
                }))
            });
            let record = RecordedVerification {
                turn_id: tool.turn_id.clone(),
                tool_call_id: tool.tool_call_id.clone(),
                command,
                conclusion,
                exit_code,
                elapsed_ms,
                workspace_ids,
                cwd_workspace_id,
                cwd,
                subsequent_edit,
                uncertain_edit,
                background,
                file_baseline,
            };
            Some(RecordedVerificationCall {
                tool,
                record,
                requested_at: item.ledger_index,
                latest_selected_edit,
            })
        })
}

#[cfg(test)]
mod branch_comparison_tests {
    use super::*;
    use std::{path::Path, process::Command};

    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = Command::new("/usr/bin/git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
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
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn resolves_branch_endpoints_independently_of_file_listing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| git(root, arguments);
        git(&["init", "--quiet"]);
        std::fs::write(root.join("tracked.txt"), "ancestor\n").unwrap();
        git(&["add", "tracked.txt"]);
        let base_tree = git(&["write-tree"]);
        let ancestor = git(&["commit-tree", &base_tree, "-m", "ancestor"]);
        let base = git(&["commit-tree", &base_tree, "-p", &ancestor, "-m", "base"]);
        std::fs::write(root.join("tracked.txt"), "head\n").unwrap();
        git(&["add", "tracked.txt"]);
        let head_tree = git(&["write-tree"]);
        let head = git(&["commit-tree", &head_tree, "-p", &ancestor, "-m", "head"]);
        git(&["update-ref", "refs/heads/base-ref", &base]);
        git(&["update-ref", "refs/heads/head-ref", &head]);

        let workspace =
            ManagedWorkspace::open(root, WorkspaceId::new("branch-comparison-test").unwrap())
                .unwrap();
        let cancel = ProcessCancellation::default();
        let resolve = |comparison| {
            resolve_branch_comparison(&workspace, "head-ref", "base-ref", comparison, &cancel)
                .unwrap()
        };
        assert_eq!(
            resolve(ReviewComparisonMode::Exact),
            ResolvedBranchComparison {
                head: head.clone(),
                base_ref_commit: base.clone(),
                baseline: base.clone(),
            }
        );
        let merge = resolve(ReviewComparisonMode::MergeBase);
        assert_eq!(merge.head, head);
        assert_eq!(merge.base_ref_commit, base);
        assert_eq!(merge.baseline, ancestor);

        let advanced_base = git(&["commit-tree", &base_tree, "-p", &base, "-m", "advance base"]);
        git(&["update-ref", "refs/heads/base-ref", &advanced_base]);
        let moved = resolve(ReviewComparisonMode::MergeBase);
        assert_eq!(moved.head, merge.head);
        assert_eq!(moved.base_ref_commit, advanced_base);
        assert_ne!(moved.base_ref_commit, merge.base_ref_commit);
        assert_eq!(moved.baseline, merge.baseline);
        assert_eq!(resolve(ReviewComparisonMode::Exact).baseline, advanced_base);

        for (head_ref, base_ref, missing_ref, expected) in [
            (
                "head-ref",
                "missing-base",
                "missing-base",
                "base reference \"missing-base\"",
            ),
            (
                "missing-head",
                "base-ref",
                "missing-head",
                "head reference \"missing-head\"",
            ),
        ] {
            let error = resolve_branch_comparison(
                &workspace,
                head_ref,
                base_ref,
                ReviewComparisonMode::Exact,
                &cancel,
            )
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(
                error.to_string().contains("Git inspection failed"),
                "{error}"
            );
            let original = resolve_commit(&workspace, missing_ref, true, &cancel).unwrap_err();
            assert_eq!(error.kind(), original.kind());
            assert!(
                error.to_string().contains(original.to_string().as_str()),
                "{error}"
            );
        }

        let cancelled = ProcessCancellation::default();
        cancelled.cancel();
        let original = resolve_commit(&workspace, "base-ref", true, &cancelled).unwrap_err();
        let error = resolve_branch_comparison(
            &workspace,
            "head-ref",
            "base-ref",
            ReviewComparisonMode::Exact,
            &cancelled,
        )
        .unwrap_err();
        assert_eq!(error.kind(), original.kind());
        assert_eq!(error.to_string(), original.to_string());

        let scope = ChangeScope::Branch {
            head: "head-ref".into(),
            base: "base-ref".into(),
            comparison: ReviewComparisonMode::MergeBase,
        };
        let listing = list_workspace_changes(&workspace, &scope, &cancel).unwrap();
        assert_eq!(listing.files[0].path, "tracked.txt");
        std::fs::remove_file(
            root.join(".git/objects")
                .join(&head_tree[..2])
                .join(&head_tree[2..]),
        )
        .unwrap();
        assert_eq!(resolve(ReviewComparisonMode::MergeBase), moved);
        assert!(list_workspace_changes(&workspace, &scope, &cancel).is_err());
    }
}

#[cfg(test)]
mod managed_history_tests {
    use super::*;
    use codepursuit_core::{
        SemanticLedgerEntry, ToolIntent, ToolPrincipal, ToolPrincipalKind, ToolProposal,
    };
    use codepursuit_protocol::{
        CanonicalToolOutcome, EffectId, EffectOutcome, EffectToolOutcome, EventSequence, SessionId,
        ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity,
    };
    use serde_json::{Value, json};

    struct HistoryCall {
        intent: ToolIntent,
        proposal: ToolProposal,
    }

    struct HistoryFixture {
        primary: ManagedWorkspace,
        linked: ManagedWorkspace,
        ledger: Vec<SemanticLedgerEntry>,
        session: SessionId,
        turn: TurnId,
        attempt: ModelAttemptId,
        _directory: tempfile::TempDir,
    }

    impl HistoryFixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let primary_path = directory.path().join("primary");
            let linked_path = directory.path().join("linked");
            for root in [&primary_path, &linked_path] {
                std::fs::create_dir(root).unwrap();
                std::fs::write(root.join("answer.py"), "return 42\n").unwrap();
                std::fs::write(root.join("old:name.rs"), "old\n").unwrap();
            }
            Self {
                primary: ManagedWorkspace::open(
                    &primary_path,
                    WorkspaceId::new("primary").unwrap(),
                )
                .unwrap(),
                linked: ManagedWorkspace::open(&linked_path, WorkspaceId::new("linked").unwrap())
                    .unwrap(),
                ledger: Vec::new(),
                session: SessionId::new("verification-history-session").unwrap(),
                turn: TurnId::new("verification-history-turn").unwrap(),
                attempt: ModelAttemptId::new("verification-history-attempt").unwrap(),
                _directory: directory,
            }
        }

        fn plan(&self, id: &str, operation: &str, arguments: Value) -> HistoryCall {
            let id = ToolCallId::new(id).unwrap();
            let arguments = arguments.to_string();
            let intent = crate::BuiltinToolPlanner::new(&self.primary)
                .with_linked_workspace(Some(&self.linked))
                .plan_intent(&self.attempt, id.clone(), operation, &arguments)
                .unwrap();
            HistoryCall {
                intent,
                proposal: ToolProposal::new(id, operation, arguments).unwrap(),
            }
        }

        fn verification(&self, id: &str, roots: &[&str], command: &str) -> HistoryCall {
            self.plan(
                id,
                crate::VERIFICATION_RUN_OPERATION,
                json!({
                    "argv": [command], "workspace_ids": roots, "cwd_workspace_id": roots[0],
                    "timeout_ms": 2000, "filesystem_scope": "host", "network_scope": "host"
                }),
            )
        }

        fn verification_with_files(&self, id: &str, argv: &[&str], files: Value) -> HistoryCall {
            self.plan(
                id,
                crate::VERIFICATION_RUN_OPERATION,
                json!({
                    "argv": argv, "workspace_ids": ["primary", "linked"],
                    "cwd_workspace_id": "primary", "timeout_ms": 5000,
                    "filesystem_scope": "host", "network_scope": "host",
                    "baseline_files": files
                }),
            )
        }

        fn read_only_journal(&self) -> SqliteRuntimeJournal {
            let path = self._directory.path().join("verification-bindings.db");
            let mut journal = SqliteRuntimeJournal::create(&path, self.session.clone()).unwrap();
            journal.bind_workspace_root(self.primary.binding()).unwrap();
            journal.bind_workspace_root(self.linked.binding()).unwrap();
            drop(journal);
            SqliteRuntimeJournal::open_read_only(path, self.session.clone()).unwrap()
        }

        fn open_workspace(&self, id: &WorkspaceId) -> Result<Arc<ManagedWorkspace>, String> {
            let root = if id == self.primary.binding().workspace_id() {
                self.primary.root_path()
            } else if id == self.linked.binding().workspace_id() {
                self.linked.root_path()
            } else {
                return Err("Workspace root unavailable".to_owned());
            };
            ManagedWorkspace::open(root, id.clone())
                .map(Arc::new)
                .map_err(|error| error.to_string())
        }

        fn background_verification(&self, id: &str) -> HistoryCall {
            self.plan(
                id,
                crate::VERIFICATION_RUN_OPERATION,
                json!({
                    "argv": ["/bin/sh", "-c", "printf '%s' 'two words'", ""],
                    "workspace_ids": ["primary"], "cwd_workspace_id": "primary",
                    "background": true
                }),
            )
        }

        fn background_verification_with_files(&self, id: &str, files: Value) -> HistoryCall {
            self.plan(
                id,
                crate::VERIFICATION_RUN_OPERATION,
                json!({
                    "argv": ["/bin/true"], "workspace_ids": ["primary", "linked"],
                    "cwd_workspace_id": "primary", "background": true,
                    "baseline_files": files
                }),
            )
        }

        fn background_task(
            &self,
            call: &HistoryCall,
            task_id: &str,
            state: &str,
            terminal: Option<Value>,
        ) -> BackgroundTaskView {
            BackgroundTaskView {
                task_id: task_id.to_owned(),
                launch: Some(crate::BackgroundProcessLaunchView {
                    attempt_id: self.attempt.as_str().to_owned(),
                    effect_id: call.intent.effects()[0].effect_id().as_str().to_owned(),
                }),
                state: state.to_owned(),
                ready: true,
                kind: "process".to_owned(),
                program: "truncated display".to_owned(),
                cwd: None,
                timeout_ms: 120_000,
                terminal_json: terminal.map(|value| value.to_string()),
                objective: None,
                child_session_id: None,
                model: None,
                effort: None,
            }
        }

        fn json_result(value: Value) -> ToolResult {
            ToolResult::json(
                value.to_string(),
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap()
        }

        fn patch(&self, id: &str, root: &str) -> HistoryCall {
            self.plan(
                id,
                crate::WORKSPACE_PATCH_OPERATION,
                json!({
                    "workspace_id": root, "path": "answer.py",
                    "edits": [{"old_text": "return 42", "new_text": "return 0"}]
                }),
            )
        }

        fn local_rewind(&self, id: &str) -> HistoryCall {
            let planned = self.patch(id, "primary");
            let intent = ToolIntent::new(
                planned.intent.tool_call_id().clone(),
                ToolPrincipal::new(
                    ToolPrincipalKind::Builtin,
                    LOCAL_REWIND_PRINCIPAL_ID,
                    self.primary.binding().workspace_id().clone(),
                )
                .unwrap(),
                planned.intent.normalized_operation(),
                planned.intent.normalized_arguments(),
                planned.intent.resources().to_vec(),
                planned.intent.egress_destinations().to_vec(),
                planned.intent.effects().to_vec(),
            )
            .unwrap();
            let proposal = ToolProposal::new(
                intent.tool_call_id().clone(),
                intent.normalized_operation(),
                intent.normalized_arguments(),
            )
            .unwrap();
            HistoryCall { intent, proposal }
        }

        fn old_hook(&self) -> HistoryCall {
            let intent = codepursuit_extensions::AfterEditHook::new(
                "old-hook".to_owned(),
                vec!["/bin/true".to_owned()],
                None,
                Duration::from_secs(2),
            )
            .unwrap()
            .plan(
                &self.primary,
                codepursuit_extensions::WorkspaceTrust::Trusted,
                ToolCallId::new("old-hook").unwrap(),
                EffectId::new("old-hook-effect").unwrap(),
                &self.session,
                &self.turn,
                &self.attempt,
                None,
            )
            .unwrap();
            let proposal = ToolProposal::new(
                intent.tool_call_id().clone(),
                intent.normalized_operation(),
                intent.normalized_arguments(),
            )
            .unwrap();
            HistoryCall { intent, proposal }
        }

        fn move_file(&self, id: &str, root: &str) -> HistoryCall {
            let read = self.plan(
                "move-read",
                crate::WORKSPACE_READ_OPERATION,
                json!({"workspace_id": root, "path": "old:name.rs"}),
            );
            let result = crate::BuiltinToolExecutor::new(&self.primary)
                .with_linked_workspace(Some(&self.linked))
                .execute_intent(&read.intent)
                .unwrap();
            let version = result
                .result()
                .content()
                .as_str()
                .lines()
                .find_map(|line| line.strip_prefix("read_version: "))
                .unwrap();
            self.plan(
                id,
                crate::WORKSPACE_MOVE_OPERATION,
                json!({
                    "workspace_id": root, "source": "old:name.rs", "destination": "new.rs",
                    "read_version": version
                }),
            )
        }

        fn start(&mut self, call: &HistoryCall) {
            self.ledger
                .push(SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: self.turn.clone(),
                    attempt_id: self.attempt.clone(),
                    tool_call_id: call.intent.tool_call_id().clone(),
                    proposal: call.proposal.clone(),
                    intent: call.intent.clone(),
                });
        }

        fn finish(
            &mut self,
            call: &HistoryCall,
            outcome: EffectOutcome,
            result: Option<ToolResult>,
        ) {
            self.ledger
                .push(SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id: self.turn.clone(),
                    attempt_id: self.attempt.clone(),
                    tool_call_id: call.intent.tool_call_id().clone(),
                    intent_digest: call.intent.digest().clone(),
                    outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                        effect_id: call.intent.effects()[0].effect_id().clone(),
                        outcome,
                        result,
                    }),
                });
        }

        fn run_verification(&mut self, call: &HistoryCall) {
            let execution = crate::BuiltinToolExecutor::new(&self.primary)
                .with_linked_workspace(Some(&self.linked))
                .execute_intent(&call.intent)
                .unwrap();
            self.finish(call, execution.outcome(), Some(execution.result().clone()));
        }

        fn view(&self) -> ProductView {
            ProductView::new(
                &SessionState::new(self.session.clone()),
                &self.ledger,
                EventSequence(0),
            )
        }
    }

    #[test]
    fn incomplete_git_output_cannot_be_parsed_as_a_complete_listing() {
        const CASE_ENV: &str = "CODEPURSUIT_B08_CHANGE_CAPTURE_CASE";
        if std::env::var_os(CASE_ENV).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "changes::managed_history_tests::incomplete_git_output_cannot_be_parsed_as_a_complete_listing",
                    "--nocapture",
                ])
                .env(CASE_ENV, "1")
                .status()
                .unwrap();
            assert!(status.success(), "isolated Git output regression failed");
            return;
        }
        use rustix::process::{
            Pid, Signal, WaitOptions, kill_process, set_child_subreaper, waitpid,
        };
        set_child_subreaper(Pid::from_raw(1)).unwrap();
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                if let Ok(raw) = std::fs::read_to_string(self.0.join("child.pid"))
                    && let Ok(raw) = raw.parse()
                    && let Some(pid) = Pid::from_raw(raw)
                {
                    let _ = kill_process(pid, Signal::KILL);
                    let _ = waitpid(Some(pid), WaitOptions::empty());
                }
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root =
            std::env::temp_dir().join(format!("codepursuit-b08-changes-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let fixture = Fixture(root.clone());
        let workspace =
            ManagedWorkspace::open(&root, WorkspaceId::new("b08-changes").unwrap()).unwrap();
        let script = r#"import subprocess,sys
p = subprocess.Popen(['/bin/sleep', '30'], start_new_session=True, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
open('child.pid', 'w').write(str(p.pid))
sys.stdout.buffer.write(b'M\0src/main.rs\0'); sys.stdout.flush()
"#;
        let output = workspace
            .execute_process(
                &ProcessIntent {
                    intent_digest: IntentDigest::new("b08-changes-capture").unwrap(),
                    argv: vec!["/usr/bin/python3".into(), "-c".into(), script.into()],
                    cwd: None,
                    environment: BTreeMap::new(),
                    stdin: ProcessStdin::Null,
                    capture_limit_bytes: CAPTURE_BYTES,
                    timeout: Duration::from_secs(5),
                    requested_network: ProcessNetworkPolicy::Host,
                    requested_filesystem: ProcessFilesystemScope::None,
                },
                ProcessSandboxLevel::Guarded,
                &ProcessCancellation::default(),
                |_| {},
            )
            .unwrap();
        assert_eq!(output.stdout().bytes(), b"M\0src/main.rs\0");
        assert!(!output.stdout().was_truncated());
        let error = complete_output(&output).unwrap_err();
        assert!(error.to_string().contains("drain_deadline"), "{error}");
        let patch = render_git_patch(&output);
        assert!(
            patch
                .text
                .starts_with("Git stdout output incomplete (capture ended: drain_deadline)\n")
        );
        assert!(patch.text.contains("src/main.rs"));
        assert_eq!(patch.omitted_bytes, 0);
        drop(workspace);
        drop(fixture);
    }

    fn reference(sensitivity: CasSensitivity) -> CasBlobReferenceV1 {
        CasBlobReferenceV1::new(
            codepursuit_core::Sha256Digest::from_bytes([0; 32]),
            1,
            "text/plain",
            sensitivity,
        )
        .unwrap()
    }

    #[test]
    fn managed_diff_is_unified_and_keeps_move_content_preservation_text() {
        let diff = changed_region(
            "src/main.rs",
            ManagedMutationOperation::Replace,
            "same\nold\nmiddle\nold-two\ntail\n",
            "same\nnew\nmiddle\nnew-two\ntail\n",
        );
        assert!(diff.iter().any(|line| line == "--- a/src/main.rs"));
        assert!(diff.iter().any(|line| line == "+++ b/src/main.rs"));
        assert!(diff.iter().any(|line| line == "-old"));
        assert!(diff.iter().any(|line| line == "+new"));
        assert!(diff.iter().any(|line| line == " middle"));
        assert!(!diff.iter().any(|line| line == "-middle"));
        assert!(!diff.iter().any(|line| line == "+middle"));

        let move_diff = managed_mutation_diff(
            ManagedMutationOperation::Move,
            "old.txt",
            None,
            None,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(move_diff.len(), 1);
        assert_eq!(
            move_diff[0],
            "atomic rename; file content and mode are preserved"
        );

        assert!(
            changed_region("new.txt", ManagedMutationOperation::Create, "", "new\n")[0]
                .contains("/dev/null")
        );
        assert!(
            changed_region("old.txt", ManagedMutationOperation::Delete, "old\n", "")[1]
                .contains("/dev/null")
        );
    }

    #[test]
    fn managed_diff_reports_sensitive_binary_and_unavailable_content() {
        let sensitive = reference(CasSensitivity::Sensitive);
        let proposed = reference(CasSensitivity::Workspace);
        let error = managed_mutation_diff(
            ManagedMutationOperation::Replace,
            "note.txt",
            Some(&sensitive),
            Some(&proposed),
            |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(error, "backup content is Sensitive");

        let error = managed_mutation_diff(
            ManagedMutationOperation::Create,
            "note.txt",
            None,
            Some(&proposed),
            |_| Ok(vec![0xff]),
        )
        .unwrap_err();
        assert_eq!(error, "proposal content is binary");

        let error = managed_mutation_diff(
            ManagedMutationOperation::Create,
            "note.txt",
            None,
            Some(&proposed),
            |_| Ok(b"valid UTF-8\0with NUL".to_vec()),
        )
        .unwrap_err();
        assert_eq!(error, "proposal content is binary");

        let error = managed_mutation_diff(
            ManagedMutationOperation::Create,
            "note.txt",
            None,
            Some(&proposed),
            |_| Err("missing CAS content".to_owned()),
        )
        .unwrap_err();
        assert_eq!(error, "proposal CAS read failed: missing CAS content");
    }

    #[test]
    fn history_query_validates_path_and_returns_empty_history_without_reading_cas() {
        let projection = SessionState::new(SessionId::new("changes-history-empty").unwrap());
        let workspace_id = WorkspaceId::new("changes-history-root").unwrap();
        let history = managed_mutation_history(
            &projection,
            &workspace_id,
            "deleted/file.txt",
            |_| unreachable!(),
        )
        .unwrap();
        assert!(history.is_empty());
        assert_eq!(
            managed_mutation_history(
                &projection,
                &workspace_id,
                "../outside.txt",
                |_| unreachable!()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn verification_history_reconstructs_pass_edit_and_failure_from_ledger() {
        let mut fixture = HistoryFixture::new();
        let passed = fixture.verification("passed", &["primary"], "/bin/true");
        fixture.start(&passed);
        fixture.run_verification(&passed);
        let mut live = fixture.view();

        let patch = fixture.patch("patch-call", "primary");
        fixture.start(&patch);
        fixture.finish(&patch, EffectOutcome::Applied, None);
        let failed = fixture.verification("failed", &["primary"], "/bin/false");
        fixture.start(&failed);
        fixture.run_verification(&failed);
        let projection = SessionState::new(fixture.session.clone());
        live.update(&projection, &fixture.ledger, EventSequence(0));
        let results = recorded_verifications(&fixture.view());
        assert_eq!(
            serde_json::to_value(recorded_verifications(&live)).unwrap(),
            serde_json::to_value(&results).unwrap()
        );
        assert_eq!(results.len(), 2);
        assert_eq!(
            (results[0].conclusion.as_str(), results[0].exit_code),
            ("passed", Some(0))
        );
        assert_eq!(
            results[0].subsequent_edit,
            Some(RecordedVerificationEdit {
                workspace_id: WorkspaceId::new("primary").unwrap(),
                path: "answer.py".to_owned(),
                tool_call_id: ToolCallId::new("patch-call").unwrap(),
            })
        );
        assert_eq!(
            (results[1].conclusion.as_str(), results[1].exit_code),
            ("failed", Some(1))
        );
        assert_eq!(results[1].subsequent_edit, None);
        let json = serde_json::to_value(&results).unwrap();
        assert_eq!(
            json[0]["subsequent_edit"],
            json!({
                "workspace_id": "primary", "path": "answer.py", "tool_call_id": "patch-call"
            })
        );
        assert!(json[1].get("subsequent_edit").is_none());

        let mut output = Vec::new();
        write_managed_history(
            &mut output,
            "session",
            &WorkspaceId::new("primary").unwrap(),
            "answer.py",
            &[],
            &results,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("passed · /bin/true · exit 0"), "{output}");
        assert!(
            output.contains("Edited after check: primary:answer.py"),
            "{output}"
        );
        assert!(output.contains("failed · /bin/false · exit 1"), "{output}");
        assert_eq!(output.matches("Edited after check:").count(), 1);
    }

    #[test]
    fn background_verification_requires_applied_launch_and_durable_exit() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification("background-check");
        fixture.start(&check);
        fixture.finish(
            &check,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation": "verification.run", "task_id": "task-1",
                "state": "running", "ready": true
            }))),
        );
        let mut view = fixture.view();
        view.background_tasks
            .push(fixture.background_task(&check, "task-1", "running", None));

        let running = recorded_verifications(&view);
        assert_eq!(running[0].conclusion, "no conclusion (running)");
        assert!(running[0].file_baseline.is_none());
        assert!(
            serde_json::to_value(&running[0])
                .unwrap()
                .get("file_baseline")
                .is_none()
        );
        let background = running[0].background.as_ref().unwrap();
        assert_eq!(
            background.argv,
            ["/bin/sh", "-c", "printf '%s' 'two words'", ""]
        );
        assert_eq!(background.task_id.as_deref(), Some("task-1"));
        assert_eq!(background.attempt_id, fixture.attempt);
        assert_eq!(background.effect_id, *check.intent.effects()[0].effect_id());
        assert_eq!(background.state, "running");
        assert!(
            serde_json::to_value(&running[0])
                .unwrap()
                .get("uncertain_edit")
                .is_none()
        );

        for (state, terminal, conclusion, exit_code) in [
            (
                "exited",
                json!({"state":"exited", "exit_code":0, "output_unavailable":["stdout"]}),
                "passed",
                Some(0),
            ),
            (
                "exited",
                json!({"state":"exited", "exit_code":2}),
                "failed",
                Some(2),
            ),
            (
                "exited",
                json!({"state":"exited", "exit_code":null}),
                "failed",
                None,
            ),
            (
                "cancelled",
                json!({"state":"cancelled"}),
                "no conclusion (cancelled)",
                None,
            ),
            (
                "timed_out",
                json!({"state":"timed_out"}),
                "no conclusion (timed_out)",
                None,
            ),
            (
                "outcome_unknown",
                json!({"state":"outcome_unknown"}),
                "no conclusion (outcome_unknown)",
                None,
            ),
            (
                "failed",
                json!({"state":"failed"}),
                "no conclusion (launch_failed)",
                None,
            ),
        ] {
            view.background_tasks[0] =
                fixture.background_task(&check, "task-1", state, Some(terminal));
            let result = recorded_verifications(&view).remove(0);
            assert_eq!(result.background.as_ref().unwrap().state, state);
            assert!(result.file_baseline.is_none());
            assert_eq!(
                (result.conclusion.as_str(), result.exit_code),
                (conclusion, exit_code)
            );
        }
        view.background_tasks[0] = fixture.background_task(
            &check,
            "task-1",
            "exited",
            Some(json!({"state":"exited", "exit_code":0})),
        );
        let ProductViewContent::Tool(tool) = &mut view.items[0].content else {
            panic!("check is a tool")
        };
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            panic!("check has an effect")
        };
        effect.outcome = EffectOutcome::OutcomeUnknown;
        let unknown = recorded_verifications(&view).remove(0);
        assert_eq!(unknown.conclusion, "no conclusion (launch outcome unknown)");
        assert_eq!(unknown.exit_code, Some(0));
        assert_eq!(unknown.background.unwrap().state, "exited");
    }

    #[test]
    fn unstarted_background_failures_survive_without_a_task_row() {
        for error in ["background_task_capacity", "goal_terminal"] {
            let mut fixture = HistoryFixture::new();
            let check = fixture.background_verification("no-task");
            fixture.start(&check);
            fixture.finish(
                &check,
                EffectOutcome::Failed,
                Some(HistoryFixture::json_result(json!({
                    "operation": "verification.run", "state": "failed", "ready": false,
                    "termination": "not_started", "error": error
                }))),
            );
            let result = recorded_verifications(&fixture.view()).remove(0);
            assert!(result.conclusion.contains(error));
            let background = result.background.unwrap();
            assert_eq!(background.state, "launch_failed");
            assert_eq!(background.task_id, None);
        }

        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification("forked-check");
        fixture.start(&check);
        fixture.finish(&check, EffectOutcome::Applied, Some(HistoryFixture::json_result(json!({
            "operation":"verification.run", "task_id":"old-task", "state":"running", "ready":true
        }))));
        assert!(recorded_verifications(&fixture.view()).is_empty());
    }

    #[test]
    fn background_edit_order_uses_consistent_terminal_observation() {
        let mut fixture = HistoryFixture::new();
        let crossing = fixture.patch("crossing", "primary");
        fixture.start(&crossing);
        let check = fixture.background_verification("background-check");
        fixture.start(&check);
        fixture.finish(
            &check,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation":"verification.run", "task_id":"task-1", "state":"running", "ready":true
            }))),
        );
        fixture.finish(&crossing, EffectOutcome::Applied, None);
        let overlap = fixture.patch("overlap", "primary");
        fixture.start(&overlap);
        fixture.finish(&overlap, EffectOutcome::Applied, None);
        let status = fixture.plan(
            "status",
            crate::PROCESS_TASK_STATUS_OPERATION,
            json!({"task_id":"task-1"}),
        );
        fixture.start(&status);
        fixture.finish(
            &status,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation":"process.task.status", "task_id":"task-1", "state":"exited",
                "complete":true, "exit_code":0
            }))),
        );
        let later = fixture.patch("after-observation", "primary");
        fixture.start(&later);
        fixture.finish(&later, EffectOutcome::Applied, None);
        let mut view = fixture.view();
        view.background_tasks.push(fixture.background_task(
            &check,
            "task-1",
            "exited",
            Some(json!({"state":"exited", "exit_code":0})),
        ));

        let result = recorded_verifications(&view).remove(0);
        assert_eq!(
            result.subsequent_edit.unwrap().tool_call_id.as_str(),
            "after-observation"
        );
        assert_eq!(
            result.uncertain_edit.unwrap().tool_call_id.as_str(),
            "crossing"
        );

        view.background_tasks[0].terminal_json =
            Some(json!({"state":"exited", "exit_code":1}).to_string());
        let result = recorded_verifications(&view).remove(0);
        assert!(result.subsequent_edit.is_none());
        assert_eq!(
            result.uncertain_edit.unwrap().tool_call_id.as_str(),
            "crossing"
        );
        assert_eq!(result.conclusion, "failed");

        view.background_tasks[0].terminal_json =
            Some(json!({"state":"exited", "exit_code":0}).to_string());
        let status_item = view.items.iter_mut().find(|item| {
            matches!(&item.content, ProductViewContent::Tool(tool) if tool.operation == crate::PROCESS_TASK_STATUS_OPERATION)
        }).unwrap();
        let ProductViewContent::Tool(status_tool) = &mut status_item.content else {
            unreachable!()
        };
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut status_tool.outcome else {
            unreachable!()
        };
        effect.result = Some(HistoryFixture::json_result(json!({
            "task_id":"task-1", "state":"exited", "complete":false, "exit_code":0
        })));
        assert!(recorded_verifications(&view)[0].subsequent_edit.is_none());
        let status_item = view.items.iter_mut().find(|item| {
            matches!(&item.content, ProductViewContent::Tool(tool) if tool.operation == crate::PROCESS_TASK_STATUS_OPERATION)
        }).unwrap();
        let ProductViewContent::Tool(status_tool) = &mut status_item.content else {
            unreachable!()
        };
        status_tool.operation = crate::PROCESS_TASK_STOP_OPERATION.to_owned();
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut status_tool.outcome else {
            unreachable!()
        };
        effect.result = Some(HistoryFixture::json_result(json!({
            "task_id":"task-1", "state":"exited", "confirmed_reap":false, "exit_code":0
        })));
        assert_eq!(
            recorded_verifications(&view)[0]
                .subsequent_edit
                .as_ref()
                .unwrap()
                .tool_call_id
                .as_str(),
            "after-observation"
        );
    }

    #[test]
    fn goal_selection_keeps_the_last_settlement_for_the_same_path() {
        let mut fixture = HistoryFixture::new();
        let first = fixture.patch("first", "primary");
        let second = fixture.patch("second", "primary");
        fixture.start(&first);
        fixture.start(&second);
        fixture.finish(&second, EffectOutcome::Applied, None);
        for pending in [true, false] {
            if !pending {
                fixture.finish(&first, EffectOutcome::Applied, None);
            }
            let mut view = fixture.view();
            if pending {
                let ProductViewContent::Tool(tool) = &mut view.items[0].content else {
                    panic!("first edit is a tool")
                };
                tool.state = ToolViewState::Running;
            }
            let (at, id) = verification_index(&view)
                .latest_selected([("primary", "answer.py")].into_iter())
                .unwrap();
            assert_eq!(id.as_str(), "first");
            assert_eq!(
                at,
                if pending {
                    u64::MAX
                } else {
                    view.items[0].updated_at
                }
            );
        }
    }

    #[test]
    fn unresolved_managed_edits_are_described_as_possible() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification("background-check");
        fixture.start(&check);
        fixture.finish(
            &check,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation":"verification.run", "task_id":"task-1", "state":"running", "ready":true
            }))),
        );
        let edit = fixture.patch("unresolved-edit", "primary");
        fixture.start(&edit);
        let mut view = fixture.view();
        view.background_tasks
            .push(fixture.background_task(&check, "task-1", "running", None));
        for state in [
            ToolViewState::Prepared,
            ToolViewState::Running,
            ToolViewState::OutcomeUnknown,
        ] {
            let ProductViewContent::Tool(edit_tool) = &mut view.items[1].content else {
                panic!("edit is a tool")
            };
            edit_tool.state = state;
            let result = recorded_verifications(&view);
            assert!(result[0].subsequent_edit.is_none());
            assert_eq!(
                result[0]
                    .uncertain_edit
                    .as_ref()
                    .unwrap()
                    .tool_call_id
                    .as_str(),
                "unresolved-edit"
            );
            let mut output = Vec::new();
            write_verification_history_rows(&mut output, &result).unwrap();
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .contains("Possible managed edit")
            );
        }
    }

    #[test]
    fn background_task_binding_uses_attempt_and_effect() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification("same-call");
        fixture.start(&check);
        fixture.finish(
            &check,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation":"verification.run", "task_id":"task-1", "state":"running", "ready":true
            }))),
        );
        let mut view = fixture.view();
        let mut other_item = view.items[0].clone();
        other_item.ledger_index += 2;
        other_item.updated_at += 2;
        let ProductViewContent::Tool(other_tool) = &mut other_item.content else {
            panic!("check is a tool")
        };
        other_tool.attempt_id = ModelAttemptId::new("other-attempt").unwrap();
        let Some(CanonicalToolOutcome::Effect(other_effect)) = &mut other_tool.outcome else {
            panic!("check has an effect")
        };
        other_effect.result = Some(HistoryFixture::json_result(json!({
            "operation":"verification.run", "task_id":"task-2", "state":"running", "ready":true
        })));
        view.items.push(other_item);
        let first = fixture.background_task(&check, "task-1", "running", None);
        let mut second = fixture.background_task(
            &check,
            "task-2",
            "exited",
            Some(json!({"state":"exited", "exit_code":0})),
        );
        second.launch.as_mut().unwrap().attempt_id = "other-attempt".to_owned();
        view.background_tasks.extend([first, second]);
        let results = recorded_verifications(&view);
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].background.as_ref().unwrap().task_id.as_deref(),
            Some("task-1")
        );
        assert_eq!(results[0].conclusion, "no conclusion (running)");
        assert_eq!(
            results[1].background.as_ref().unwrap().task_id.as_deref(),
            Some("task-2")
        );
        assert_eq!(results[1].conclusion, "passed");
    }

    #[test]
    fn verification_history_uses_visible_roots_for_planned_move_resources() {
        let mut fixture = HistoryFixture::new();
        for (id, roots) in [
            ("primary-check", &["primary"][..]),
            ("linked-check", &["linked"][..]),
            ("both-check", &["primary", "linked"][..]),
        ] {
            let check = fixture.verification(id, roots, "/bin/true");
            fixture.start(&check);
            fixture.run_verification(&check);
        }
        let old_hook = fixture.old_hook();
        fixture.start(&old_hook);
        fixture.finish(
            &old_hook,
            EffectOutcome::Applied,
            Some(
                ToolResult::json(
                    r#"{"exit_code":0,"termination":"exited"}"#,
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            ),
        );
        let linked_move = fixture.move_file("linked-move", "linked");
        fixture.start(&linked_move);
        fixture.finish(&linked_move, EffectOutcome::Applied, None);
        let primary_move = fixture.move_file("primary-move", "primary");
        fixture.start(&primary_move);
        fixture.finish(&primary_move, EffectOutcome::Applied, None);

        let results = recorded_verifications(&fixture.view());
        let edit = |index: usize| results[index].subsequent_edit.as_ref().unwrap();
        assert_eq!(
            (
                edit(0).workspace_id.as_str(),
                edit(0).path.as_str(),
                edit(0).tool_call_id.as_str()
            ),
            ("primary", "old:name.rs", "primary-move")
        );
        assert_eq!(
            (
                edit(1).workspace_id.as_str(),
                edit(1).path.as_str(),
                edit(1).tool_call_id.as_str()
            ),
            ("linked", "old:name.rs", "linked-move")
        );
        assert_eq!(edit(2).tool_call_id.as_str(), "linked-move");
        assert_eq!(results[3].workspace_ids, None);
        assert_eq!(results[3].subsequent_edit, None);
        assert_eq!(linked_move.intent.resources().len(), 2);
    }

    #[test]
    fn verification_history_requires_applied_managed_rewind() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.verification("check", &["primary"], "/bin/true");
        fixture.start(&check);
        fixture.run_verification(&check);
        let failed_patch = fixture.patch("failed-patch", "primary");
        fixture.start(&failed_patch);
        fixture.finish(&failed_patch, EffectOutcome::Failed, None);
        for (id, outcome) in [
            ("failed", EffectOutcome::Failed),
            ("unknown", EffectOutcome::OutcomeUnknown),
        ] {
            let rewind = fixture.local_rewind(id);
            fixture.start(&rewind);
            fixture.finish(&rewind, outcome, None);
        }
        let pending = fixture.local_rewind("pending");
        fixture.start(&pending);
        assert_eq!(
            recorded_verifications(&fixture.view())[0].subsequent_edit,
            None
        );

        let applied = fixture.local_rewind("applied-rewind");
        fixture.start(&applied);
        fixture.finish(&applied, EffectOutcome::Applied, None);
        let results = recorded_verifications(&fixture.view());
        let edit = results[0].subsequent_edit.as_ref().unwrap();
        assert_eq!(
            (
                edit.workspace_id.as_str(),
                edit.path.as_str(),
                edit.tool_call_id.as_str()
            ),
            ("primary", "answer.py", "applied-rewind")
        );
    }

    #[test]
    fn overlapping_checks_require_an_intent_after_each_settlement() {
        let mut fixture = HistoryFixture::new();
        let first = fixture.verification("first", &["primary"], "/bin/true");
        let second = fixture.verification("second", &["primary"], "/bin/false");
        let overlap = fixture.patch("overlap", "primary");
        fixture.start(&first);
        fixture.start(&second);
        fixture.start(&overlap);
        fixture.run_verification(&first);
        let after_first = fixture.patch("after-first", "primary");
        fixture.start(&after_first);
        fixture.finish(&overlap, EffectOutcome::Applied, None);
        fixture.finish(&after_first, EffectOutcome::Applied, None);
        fixture.run_verification(&second);
        let after_second = fixture.patch("after-second", "primary");
        fixture.start(&after_second);
        fixture.finish(&after_second, EffectOutcome::Applied, None);

        let results = recorded_verifications(&fixture.view());
        assert_eq!(
            results[0]
                .subsequent_edit
                .as_ref()
                .unwrap()
                .tool_call_id
                .as_str(),
            "after-first"
        );
        assert_eq!(
            results[1]
                .subsequent_edit
                .as_ref()
                .unwrap()
                .tool_call_id
                .as_str(),
            "after-second"
        );
        assert_eq!(results[1].conclusion, "failed");
    }

    #[test]
    fn background_process_and_old_checks_keep_their_existing_history_shape() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification("old-background-check");
        let process = fixture.plan(
            "ordinary-background-process",
            crate::PROCESS_RUN_OPERATION,
            json!({"argv": ["/bin/true"], "background": true}),
        );
        for (call, operation, task_id) in [
            (&check, crate::VERIFICATION_RUN_OPERATION, "old-check-task"),
            (&process, crate::PROCESS_RUN_OPERATION, "ordinary-task"),
        ] {
            fixture.start(call);
            fixture.finish(
                call,
                EffectOutcome::Applied,
                Some(HistoryFixture::json_result(json!({
                    "operation": operation, "task_id": task_id,
                    "state": "running", "ready": true
                }))),
            );
        }
        let mut view = fixture.view();
        view.background_tasks = vec![
            fixture.background_task(
                &process,
                "ordinary-task",
                "exited",
                Some(json!({"state": "exited", "exit_code": 0})),
            ),
            fixture.background_task(
                &check,
                "old-check-task",
                "exited",
                Some(json!({"state": "exited", "exit_code": 0})),
            ),
        ];
        let results = recorded_verifications(&view);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].conclusion, "passed");
        assert!(results[0].file_baseline.is_none());
        assert!(
            serde_json::to_value(&results[0])
                .unwrap()
                .get("file_baseline")
                .is_none()
        );
    }

    #[test]
    fn background_file_baseline_projects_terminal_versions_and_compares_current_file() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification_with_files(
            "background-file-check",
            json!([
                {"workspace_id": "primary", "path": "answer.py"},
                {"workspace_id": "linked", "path": "answer.py"}
            ]),
        );
        let path = WorkspaceRelativePathV1::new("answer.py".to_owned()).unwrap();
        let version = fixture
            .primary
            .read_file_metadata(&path)
            .unwrap()
            .read_version()
            .to_owned();
        let linked_version = fixture
            .linked
            .read_file_metadata(&path)
            .unwrap()
            .read_version()
            .to_owned();
        fixture.start(&check);
        fixture.finish(
            &check,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation": "verification.run", "task_id": "task-file",
                "state": "running", "ready": true
            }))),
        );
        let mut view = fixture.view();
        view.background_tasks
            .push(fixture.background_task(&check, "task-file", "running", None));

        let running = recorded_verifications(&view).remove(0);
        assert_eq!(running.conclusion, "no conclusion (running)");
        let baseline = running.file_baseline.unwrap();
        assert!(baseline.observation_issue.is_some());
        assert_eq!(
            (
                baseline.files[0].before.as_ref(),
                baseline.files[0].after.as_ref()
            ),
            (None, None)
        );

        view.background_tasks[0] = fixture.background_task(
            &check,
            "task-file",
            "exited",
            Some(json!({
                "state": "exited", "exit_code": 0,
                "file_versions": [
                    {"before": {"read_version": linked_version}, "after": {"read_version": linked_version}},
                    {"before": {"read_version": version}, "after": {"read_version": version}}
                ]
            })),
        );
        let verification = recorded_verifications(&view).remove(0);
        assert_eq!(
            (verification.conclusion.as_str(), verification.exit_code),
            ("passed", Some(0))
        );
        let baseline = verification.file_baseline.as_ref().unwrap();
        assert_eq!(baseline.session_id, fixture.session);
        assert_eq!(baseline.attempt_id, fixture.attempt);
        assert_eq!(baseline.effect_id, *check.intent.effects()[0].effect_id());
        assert!(baseline.observation_issue.is_none());
        assert_eq!(baseline.files[0].workspace_id.as_str(), "linked");
        assert_eq!(baseline.files[0].path, "answer.py");
        assert_eq!(
            baseline.files[0].before,
            Some(VerificationFileObservation::ReadVersion {
                read_version: linked_version,
            })
        );
        assert_eq!(baseline.files[0].before, baseline.files[0].after);
        assert_eq!(baseline.files[1].workspace_id.as_str(), "primary");
        assert_eq!(baseline.files[1].path, "answer.py");
        assert_eq!(
            baseline.files[1].before,
            Some(VerificationFileObservation::ReadVersion {
                read_version: version,
            })
        );
        assert_eq!(baseline.files[1].before, baseline.files[1].after);

        let replacement = fixture.primary.root_path().join(".answer.py.tmp");
        std::fs::write(&replacement, "return 0\n").unwrap();
        std::fs::rename(replacement, fixture.primary.root_path().join("answer.py")).unwrap();
        let journal = fixture.read_only_journal();
        let VerificationFileComparison::Compared { files } = compare_verification_files(
            &verification,
            &journal,
            |id| fixture.open_workspace(id),
            || false,
        )
        .unwrap() else {
            panic!("the check declared a baseline");
        };
        assert_eq!(
            files[0].before_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[0].current_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[1].before_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[1].current_vs_after,
            VerificationFileVersionRelation::Different
        );
    }

    #[test]
    fn background_file_baseline_keeps_terminal_facts_and_launch_barrier_separate() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.background_verification_with_files(
            "background-interrupted-check",
            json!([{"workspace_id": "primary", "path": "answer.py"}]),
        );
        fixture.start(&check);
        fixture.finish(
            &check,
            EffectOutcome::Applied,
            Some(HistoryFixture::json_result(json!({
                "operation": "verification.run", "task_id": "task-interrupted",
                "state": "running", "ready": true
            }))),
        );
        let mut view = fixture.view();
        for state in ["cancelled", "timed_out"] {
            view.background_tasks = vec![fixture.background_task(
                &check,
                "task-interrupted",
                state,
                Some(json!({
                    "state": state,
                    "file_versions": [{
                        "before": {"read_version": "version-a"},
                        "after": {"error": "file is missing"}
                    }]
                })),
            )];
            let result = recorded_verifications(&view).remove(0);
            assert_eq!(result.conclusion, format!("no conclusion ({state})"));
            assert_eq!(result.exit_code, None);
            let baseline = result.file_baseline.unwrap();
            assert!(baseline.observation_issue.is_none());
            assert_eq!(
                baseline.files[0].before,
                Some(VerificationFileObservation::ReadVersion {
                    read_version: "version-a".to_owned(),
                })
            );
            assert_eq!(
                baseline.files[0].after,
                Some(VerificationFileObservation::Error {
                    error: "file is missing".to_owned(),
                })
            );
        }

        view.background_tasks[0] = fixture.background_task(
            &check,
            "task-interrupted",
            "outcome_unknown",
            Some(json!({"state": "outcome_unknown", "reason": "owner lost"})),
        );
        let unknown = recorded_verifications(&view).remove(0);
        assert_eq!(unknown.conclusion, "no conclusion (outcome_unknown)");
        let baseline = unknown.file_baseline.unwrap();
        assert!(baseline.observation_issue.is_some());
        assert_eq!(
            (
                baseline.files[0].before.as_ref(),
                baseline.files[0].after.as_ref()
            ),
            (None, None)
        );

        view.background_tasks[0] = fixture.background_task(
            &check,
            "task-interrupted",
            "exited",
            Some(json!({
                "state": "exited", "exit_code": 0,
                "file_versions": [{"before": {"read_version": "version-a"}, "after": {"read_version": "version-a"}}]
            })),
        );
        let ProductViewContent::Tool(tool) = &mut view.items[0].content else {
            panic!("check is a tool");
        };
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            panic!("check has an effect");
        };
        effect.outcome = EffectOutcome::OutcomeUnknown;
        let unknown_launch = recorded_verifications(&view).remove(0);
        assert_eq!(
            unknown_launch.conclusion,
            "no conclusion (launch outcome unknown)"
        );
        assert_eq!(unknown_launch.exit_code, Some(0));
        let baseline = unknown_launch.file_baseline.unwrap();
        assert!(baseline.observation_issue.is_none());
        assert!(baseline.files[0].before.is_some());
        assert_eq!(baseline.files[0].before, baseline.files[0].after);

        let ProductViewContent::Tool(tool) = &mut view.items[0].content else {
            panic!("check is a tool");
        };
        let saved_outcome = tool.outcome.take();
        let unconfirmed_launch = recorded_verifications(&view).remove(0);
        assert_eq!(
            unconfirmed_launch.conclusion,
            "no conclusion (launch not confirmed)"
        );
        let baseline = unconfirmed_launch.file_baseline.unwrap();
        assert!(baseline.observation_issue.is_none());
        assert!(baseline.files[0].before.is_some());

        let ProductViewContent::Tool(tool) = &mut view.items[0].content else {
            panic!("check is a tool");
        };
        tool.outcome = saved_outcome;
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            panic!("check has an effect");
        };
        effect.outcome = EffectOutcome::Failed;
        effect.result = Some(HistoryFixture::json_result(json!({
            "operation": "verification.run", "state": "failed", "ready": false,
            "termination": "not_started", "error": "background_task_capacity"
        })));
        view.background_tasks.clear();
        let failed = recorded_verifications(&view).remove(0);
        assert!(failed.conclusion.contains("background_task_capacity"));
        assert!(failed.background.unwrap().task_id.is_none());
        let baseline = failed.file_baseline.unwrap();
        assert!(baseline.observation_issue.is_some());
        assert_eq!(
            (
                baseline.files[0].before.as_ref(),
                baseline.files[0].after.as_ref()
            ),
            (None, None)
        );
        view.background_tasks.push(fixture.background_task(
            &check,
            "task-interrupted",
            "failed",
            Some(json!({"state": "failed", "termination": "not_started"})),
        ));
        let failed_task = recorded_verifications(&view).remove(0);
        assert_eq!(failed_task.background.unwrap().state, "failed");
        let baseline = failed_task.file_baseline.unwrap();
        assert!(baseline.observation_issue.is_some());
        assert_eq!(
            (
                baseline.files[0].before.as_ref(),
                baseline.files[0].after.as_ref()
            ),
            (None, None)
        );
    }

    #[test]
    fn background_file_baseline_uses_the_task_for_each_attempt_and_effect() {
        let mut fixture = HistoryFixture::new();
        let first = fixture.background_verification_with_files(
            "background-first",
            json!([{"workspace_id": "primary", "path": "answer.py"}]),
        );
        let second = fixture.background_verification_with_files(
            "background-second",
            json!([{"workspace_id": "linked", "path": "answer.py"}]),
        );
        for (call, task_id) in [(&first, "task-first"), (&second, "task-second")] {
            fixture.start(call);
            fixture.finish(
                call,
                EffectOutcome::Applied,
                Some(HistoryFixture::json_result(json!({
                    "operation": "verification.run", "task_id": task_id,
                    "state": "running", "ready": true
                }))),
            );
        }
        let mut view = fixture.view();
        let mut repeated = view.items[0].clone();
        let ProductViewContent::Tool(tool) = &mut repeated.content else {
            panic!("check is a tool");
        };
        tool.attempt_id = ModelAttemptId::new("another-attempt").unwrap();
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            panic!("check has an effect");
        };
        effect.result = Some(HistoryFixture::json_result(json!({
            "operation": "verification.run", "task_id": "task-repeated",
            "state": "running", "ready": true
        })));
        view.items.push(repeated);
        let terminal = |version: &str| {
            json!({
                "state": "exited", "exit_code": 0,
                "file_versions": [{"before": {"read_version": version}, "after": {"read_version": version}}]
            })
        };
        let mut repeated_task = fixture.background_task(
            &first,
            "task-repeated",
            "exited",
            Some(terminal("repeated-version")),
        );
        repeated_task.launch.as_mut().unwrap().attempt_id = "another-attempt".to_owned();
        view.background_tasks = vec![
            repeated_task,
            fixture.background_task(
                &second,
                "task-second",
                "exited",
                Some(terminal("second-version")),
            ),
            fixture.background_task(
                &first,
                "task-first",
                "exited",
                Some(terminal("first-version")),
            ),
        ];
        let results = recorded_verifications(&view);
        assert_eq!(results.len(), 3);
        for (task_id, attempt, effect_id, workspace, version) in [
            (
                "task-first",
                fixture.attempt.as_str(),
                first.intent.effects()[0].effect_id(),
                "primary",
                "first-version",
            ),
            (
                "task-second",
                fixture.attempt.as_str(),
                second.intent.effects()[0].effect_id(),
                "linked",
                "second-version",
            ),
            (
                "task-repeated",
                "another-attempt",
                first.intent.effects()[0].effect_id(),
                "primary",
                "repeated-version",
            ),
        ] {
            let result = results
                .iter()
                .find(|result| {
                    result.background.as_ref().unwrap().task_id.as_deref() == Some(task_id)
                })
                .unwrap();
            assert_eq!(result.conclusion, "passed");
            let baseline = result.file_baseline.as_ref().unwrap();
            assert_eq!(baseline.attempt_id.as_str(), attempt);
            assert_eq!(&baseline.effect_id, effect_id);
            assert_eq!(baseline.files[0].workspace_id.as_str(), workspace);
            assert_eq!(baseline.files[0].path, "answer.py");
            assert_eq!(
                baseline.files[0].after,
                Some(VerificationFileObservation::ReadVersion {
                    read_version: version.to_owned(),
                })
            );
        }
    }

    #[test]
    fn verification_file_baseline_tracks_atomic_save_across_roots() {
        let mut fixture = HistoryFixture::new();
        std::fs::write(
            fixture.primary.root_path().join("price.py"),
            "def total_cents(unit_cents, quantity):\n    return unit_cents * quantity\n",
        )
        .unwrap();
        std::fs::write(
            fixture.primary.root_path().join("test_price.py"),
            "import unittest\nfrom price import total_cents\nwith open('runs.log', 'a') as f: f.write('run\\n')\nclass PriceTest(unittest.TestCase):\n    def test_total(self): self.assertEqual(total_cents(125, 3), 375)\n",
        )
        .unwrap();
        std::fs::write(
            fixture.linked.root_path().join("price.py"),
            "linked price\n",
        )
        .unwrap();
        let check = fixture.verification_with_files(
            "price-check",
            &["/usr/bin/python3", "-B", "-m", "unittest", "discover"],
            json!([
                {"workspace_id": "primary", "path": "price.py"},
                {"workspace_id": "linked", "path": "price.py"},
                {"workspace_id": "primary", "path": "missing.py"}
            ]),
        );
        fixture.start(&check);
        fixture.run_verification(&check);
        let verification = recorded_verifications(&fixture.view()).remove(0);
        assert_eq!(
            (verification.conclusion.as_str(), verification.exit_code),
            ("passed", Some(0))
        );
        let baseline = verification.file_baseline.as_ref().unwrap();
        assert_eq!(baseline.session_id, fixture.session);
        assert_eq!(baseline.attempt_id, fixture.attempt);
        assert_eq!(baseline.effect_id, *check.intent.effects()[0].effect_id());
        assert!(baseline.observation_issue.is_none());
        assert_eq!(
            baseline
                .files
                .iter()
                .map(|file| (file.workspace_id.as_str(), file.path.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("linked", "price.py"),
                ("primary", "missing.py"),
                ("primary", "price.py")
            ]
        );
        assert!(matches!(
            baseline.files[1].after,
            Some(VerificationFileObservation::Error { .. })
        ));

        let replacement = fixture.primary.root_path().join(".price.py.tmp");
        std::fs::write(
            &replacement,
            "def total_cents(unit_cents, quantity):\n    return unit_cents * (quantity - 1)\n",
        )
        .unwrap();
        std::fs::rename(replacement, fixture.primary.root_path().join("price.py")).unwrap();
        let journal = fixture.read_only_journal();
        let VerificationFileComparison::Compared { files } = compare_verification_files(
            &verification,
            &journal,
            |id| fixture.open_workspace(id),
            || false,
        )
        .unwrap() else {
            panic!("the check declared a baseline");
        };
        assert_eq!(
            files[0].before_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[0].current_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[1].before_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert_eq!(
            files[1].current_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert!(matches!(
            files[1].current,
            VerificationFileObservation::Error { .. }
        ));
        assert_eq!(
            files[2].before_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[2].current_vs_after,
            VerificationFileVersionRelation::Different
        );
        assert_eq!(
            std::fs::read_to_string(fixture.primary.root_path().join("runs.log")).unwrap(),
            "run\n"
        );

        let rerun = std::process::Command::new("/usr/bin/python3")
            .args(["-B", "-m", "unittest", "discover"])
            .current_dir(fixture.primary.root_path())
            .output()
            .unwrap();
        assert_eq!(rerun.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&rerun.stderr).contains("250 != 375"));
        assert_eq!(
            (verification.conclusion.as_str(), verification.exit_code),
            ("passed", Some(0))
        );
    }

    #[test]
    fn verification_file_baseline_reports_before_after_difference_and_failed_observations() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.verification_with_files(
            "writes-while-checking",
            &["/bin/sh", "-c", "printf 'return 0\\n' > answer.py"],
            json!([
                {"workspace_id": "primary", "path": "answer.py"},
                {"workspace_id": "primary", "path": "missing.py"}
            ]),
        );
        fixture.start(&check);
        fixture.run_verification(&check);
        let verification = recorded_verifications(&fixture.view()).remove(0);
        let baseline = verification.file_baseline.as_ref().unwrap();
        assert!(matches!(
            baseline.files[1].before,
            Some(VerificationFileObservation::Error { .. })
        ));
        assert!(matches!(
            baseline.files[1].after,
            Some(VerificationFileObservation::Error { .. })
        ));
        std::fs::write(
            fixture.primary.root_path().join("missing.py"),
            "created later\n",
        )
        .unwrap();
        let journal = fixture.read_only_journal();
        let VerificationFileComparison::Compared { files } = compare_verification_files(
            &verification,
            &journal,
            |id| fixture.open_workspace(id),
            || false,
        )
        .unwrap() else {
            panic!("the check declared a baseline");
        };
        assert_eq!(
            files[0].before_vs_after,
            VerificationFileVersionRelation::Different
        );
        assert_eq!(
            files[0].current_vs_after,
            VerificationFileVersionRelation::Same
        );
        assert_eq!(
            files[1].before_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert_eq!(
            files[1].current_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert!(matches!(
            files[1].current,
            VerificationFileObservation::ReadVersion { .. }
        ));
        assert_eq!(verification.conclusion, "passed");
    }

    #[test]
    fn verification_file_comparison_stops_before_the_next_file_when_cancelled() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.verification_with_files(
            "cancel-file-comparison",
            &["/bin/true"],
            json!([
                {"workspace_id": "primary", "path": "answer.py"},
                {"workspace_id": "linked", "path": "answer.py"}
            ]),
        );
        fixture.start(&check);
        fixture.run_verification(&check);
        let verification = recorded_verifications(&fixture.view()).remove(0);
        let journal = fixture.read_only_journal();
        let checks = std::cell::Cell::new(0);
        let opened = std::cell::RefCell::new(Vec::new());
        let result = compare_verification_files(
            &verification,
            &journal,
            |id| {
                opened.borrow_mut().push(id.as_str().to_owned());
                fixture.open_workspace(id)
            },
            || {
                let count = checks.get();
                checks.set(count + 1);
                count != 0
            },
        );
        assert!(result.unwrap_err().contains("cancelled"));
        assert_eq!(*opened.borrow(), vec!["linked"]);
    }

    #[test]
    fn verification_file_baseline_handles_old_checks_missing_roots_and_wrong_bindings() {
        let mut fixture = HistoryFixture::new();
        let old = fixture.verification("old-check", &["primary"], "/bin/true");
        fixture.start(&old);
        fixture.run_verification(&old);
        let check = fixture.verification_with_files(
            "new-check",
            &["/bin/true"],
            json!([
                {"workspace_id": "primary", "path": "answer.py"},
                {"workspace_id": "linked", "path": "answer.py"}
            ]),
        );
        fixture.start(&check);
        fixture.run_verification(&check);
        let results = recorded_verifications(&fixture.view());
        let journal = fixture.read_only_journal();
        assert!(
            serde_json::to_value(&results[0])
                .unwrap()
                .get("file_baseline")
                .is_none()
        );
        assert_eq!(
            compare_verification_files(
                &results[0],
                &journal,
                |_| panic!("old checks have no files to open"),
                || false
            )
            .unwrap(),
            VerificationFileComparison::NoBaseline
        );

        let VerificationFileComparison::Compared { files } = compare_verification_files(
            &results[1],
            &journal,
            |id| {
                if id.as_str() == "linked" {
                    Err("linked root unavailable".to_owned())
                } else {
                    fixture.open_workspace(id)
                }
            },
            || false,
        )
        .unwrap() else {
            panic!("the check declared a baseline")
        };
        assert_eq!(
            files[0].current,
            VerificationFileObservation::Error {
                error: "linked root unavailable".to_owned()
            }
        );
        assert_eq!(
            files[0].current_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert_eq!(
            files[1].current_vs_after,
            VerificationFileVersionRelation::Same
        );

        let VerificationFileComparison::Compared { files } = compare_verification_files(
            &results[1],
            &journal,
            |id| {
                if id.as_str() == "primary" {
                    ManagedWorkspace::open(fixture.linked.root_path(), id.clone())
                        .map(Arc::new)
                        .map_err(|error| error.to_string())
                } else {
                    fixture.open_workspace(id)
                }
            },
            || false,
        )
        .unwrap() else {
            panic!("the check declared a baseline")
        };
        assert!(
            matches!(&files[1].current, VerificationFileObservation::Error { error } if error.contains("binding"))
        );
        assert_eq!(
            files[1].current_vs_after,
            VerificationFileVersionRelation::Unavailable
        );

        let other = SqliteRuntimeJournal::create(
            fixture._directory.path().join("other-session.db"),
            SessionId::new("other-session").unwrap(),
        )
        .unwrap();
        assert!(
            compare_verification_files(
                &results[1],
                &other,
                |_| panic!("different Session"),
                || false
            )
            .unwrap_err()
            .contains("different Session")
        );
    }

    #[test]
    fn verification_file_baseline_binds_observations_to_attempt_and_effect() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.verification_with_files(
            "same-call",
            &["/bin/true"],
            json!([{"workspace_id": "primary", "path": "answer.py"}]),
        );
        fixture.start(&check);
        fixture.run_verification(&check);
        let mut view = fixture.view();
        let mut second = view.items.iter().find(|item| matches!(&item.content, ProductViewContent::Tool(tool) if tool.tool_call_id == *check.intent.tool_call_id())).unwrap().clone();
        let ProductViewContent::Tool(tool) = &mut second.content else {
            unreachable!()
        };
        tool.attempt_id = ModelAttemptId::new("other-attempt").unwrap();
        tool.effects[0].effect_id = EffectId::new("other-effect").unwrap();
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            unreachable!()
        };
        effect.effect_id = tool.effects[0].effect_id.clone();
        effect.result = Some(HistoryFixture::json_result(json!({
            "basis": "exit_status", "conclusion": "failed", "exit_code": 1,
            "file_versions": [{"before":{"read_version":"other-before"},"after":{"read_version":"other-after"}}]
        })));
        view.items.push(second);
        let results = recorded_verifications(&view);
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].file_baseline.as_ref().unwrap().attempt_id,
            fixture.attempt
        );
        let second = results[1].file_baseline.as_ref().unwrap();
        assert_eq!(second.attempt_id.as_str(), "other-attempt");
        assert_eq!(second.effect_id.as_str(), "other-effect");
        assert_eq!(
            second.files[0].after,
            Some(VerificationFileObservation::ReadVersion {
                read_version: "other-after".to_owned()
            })
        );
        let ProductViewContent::Tool(tool) = &mut view.items.last_mut().unwrap().content else {
            unreachable!()
        };
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            unreachable!()
        };
        effect.effect_id = EffectId::new("mismatched-effect").unwrap();
        let results = recorded_verifications(&view);
        let second = results[1].file_baseline.as_ref().unwrap();
        assert!(second.files[0].before.is_none());
        assert!(second.files[0].after.is_none());
        assert!(second.observation_issue.is_some());

        let ProductViewContent::Tool(tool) = &mut view.items.last_mut().unwrap().content else {
            unreachable!()
        };
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            unreachable!()
        };
        effect.effect_id = tool.effects[0].effect_id.clone();
        effect.outcome = EffectOutcome::OutcomeUnknown;
        let results = recorded_verifications(&view);
        let unknown = results[1].file_baseline.as_ref().unwrap();
        assert!(unknown.files[0].before.is_none());
        assert!(unknown.files[0].after.is_none());
        assert!(unknown.observation_issue.is_some());
    }

    #[test]
    fn verification_file_baseline_keeps_preflight_failure_unobserved() {
        let mut fixture = HistoryFixture::new();
        let check = fixture.plan(
            "bad-cwd",
            crate::VERIFICATION_RUN_OPERATION,
            json!({
                "argv": ["/bin/true"], "workspace_ids": ["primary"],
                "cwd_workspace_id": "primary", "cwd": "missing-dir", "timeout_ms": 5000,
                "filesystem_scope": "host", "network_scope": "host",
                "baseline_files": [{"workspace_id": "primary", "path": "answer.py"}]
            }),
        );
        fixture.start(&check);
        fixture.run_verification(&check);
        let verification = recorded_verifications(&fixture.view()).remove(0);
        assert_eq!(verification.conclusion, "no conclusion (not_started)");
        let baseline = verification.file_baseline.as_ref().unwrap();
        assert!(baseline.observation_issue.is_some());
        assert!(baseline.files[0].before.is_none());
        assert!(baseline.files[0].after.is_none());
        let journal = fixture.read_only_journal();
        let VerificationFileComparison::Compared { files } = compare_verification_files(
            &verification,
            &journal,
            |id| fixture.open_workspace(id),
            || false,
        )
        .unwrap() else {
            panic!("the check declared a baseline");
        };
        assert_eq!(
            files[0].before_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert_eq!(
            files[0].current_vs_after,
            VerificationFileVersionRelation::Unavailable
        );
        assert!(matches!(
            files[0].current,
            VerificationFileObservation::ReadVersion { .. }
        ));
    }

    #[test]
    fn recorded_verification_location_preserves_visible_roots_and_actual_cwd() {
        let primary = WorkspaceId::new("n22-primary").unwrap();
        let linked = WorkspaceId::new("n22-linked").unwrap();
        let arguments = serde_json::json!({
            "workspace_ids": ["n22-primary", "n22-linked"],
            "cwd_workspace_id": "n22-linked",
            "cwd": "work"
        });

        let (workspace_ids, cwd_workspace_id, cwd) = recorded_verification_location(&arguments);
        assert_eq!(workspace_ids, Some(vec![primary.clone(), linked.clone()]));
        assert_eq!(cwd_workspace_id, Some(linked));
        assert_eq!(cwd.as_deref(), Some("work"));

        let root_arguments = serde_json::json!({
            "workspace_ids": ["n22-primary"],
            "cwd_workspace_id": "n22-primary",
            "cwd": null
        });
        let (_, root_workspace, root_cwd) = recorded_verification_location(&root_arguments);
        assert_eq!(root_workspace, Some(primary));
        assert_eq!(root_cwd.as_deref(), Some("."));

        let old_hook_arguments = serde_json::json!({"command": ["cargo", "test"]});
        assert_eq!(
            recorded_verification_location(&old_hook_arguments),
            (None, None, None)
        );
    }

    #[test]
    fn recorded_verification_unknown_scope_serializes_and_renders_explicitly() {
        let verification = RecordedVerification {
            turn_id: codepursuit_protocol::TurnId::new("old-hook-turn").unwrap(),
            tool_call_id: ToolCallId::new("old-hook-call").unwrap(),
            command: "cargo test".to_owned(),
            conclusion: "passed".to_owned(),
            exit_code: Some(0),
            elapsed_ms: None,
            workspace_ids: None,
            cwd_workspace_id: None,
            cwd: None,
            subsequent_edit: None,
            uncertain_edit: None,
            background: None,
            file_baseline: None,
        };
        let json = serde_json::to_value(&verification).unwrap();
        assert!(json["workspace_ids"].is_null());
        assert!(json["cwd_workspace_id"].is_null());
        assert!(json["cwd"].is_null());

        let mut output = Vec::new();
        write_managed_history(
            &mut output,
            "old-hook-session",
            &WorkspaceId::new("primary").unwrap(),
            "missing.txt",
            &[],
            &[verification],
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("visible roots=[unknown]"), "{output}");
        assert!(
            output.contains("cwd_workspace_id=unknown cwd=unknown"),
            "{output}"
        );
    }
}
