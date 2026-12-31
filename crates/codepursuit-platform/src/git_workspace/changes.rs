use super::*;
use crate::{ProcessOutputChunk, ProcessOutputStream};
use std::sync::{Arc, Mutex};

const LIST_LIMIT: usize = 256 * 1024;
const GIT_SETUP: &str = r#"
set -e
/usr/bin/git init --quiet --template=/tmp/codepursuit-home --object-format="$1" /tmp/codepursuit-git
commit="$2"
shift 2
export GIT_OBJECT_DIRECTORY=/workspace/.git/objects
/usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/workspace read-tree "$commit"
"#;
const OBSERVE_GIT: &str = r#"
exec /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/workspace "$@"
"#;
const CLASSIFY_SPECIAL_FILES: &str = r#"
set +e
{
    /usr/bin/find . -xdev -path ./.git -prune -o ! -type f ! -type d ! -type l -print0
    printf '%s\n' "$?" >/tmp/codepursuit-find-status
} | /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/workspace "$@"
ignore_status=$?
if ! IFS= read -r find_status </tmp/codepursuit-find-status; then
    printf '%s\n' 'find did not report its exit status' >&2
    exit 1
fi
if [ "$find_status" -ne 0 ]; then
    printf 'find exited %s\n' "$find_status" >&2
    exit "$find_status"
fi
case "$ignore_status" in
    0|1) exit 0 ;;
    *) exit "$ignore_status" ;;
esac
"#;

/// A path in the current working files relative to the original prepared commit.
/// New files exclude current worktree .gitignore patterns; the child index is not used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorkspaceChange {
    pub path: String,
    pub status: String,
    pub old_mode: String,
    pub new_mode: String,
}

/// The exact entry at one path in the task's original commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorkspaceBaseEntry {
    pub mode: String,
    pub object_oid: String,
}

pub fn read_git_workspace_base_entry(
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
    path: &WorkspaceRelativePathV1,
    timeout: Duration,
    cancellation: &ProcessCancellation,
) -> Result<Option<GitWorkspaceBaseEntry>, GitWorkspaceError> {
    validate(workspace, prepared)?;
    crate::validate_policy_path(path)?;
    let budget = Budget {
        started: Instant::now(),
        timeout,
        cancellation,
    };
    let bytes = success(
        run(
            workspace,
            &[],
            &budget,
            "read original entry",
            arguments(
                prepared,
                &[
                    "ls-tree".into(),
                    "-z".into(),
                    prepared.commit.clone(),
                    "--".into(),
                    path.as_str().into(),
                ],
            ),
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            SMALL_OUTPUT_LIMIT,
        )?,
        "read original entry",
    )?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let invalid = || GitWorkspaceError::InvalidGitOutput {
        stage: "read original entry",
    };
    let row = bytes.strip_suffix(&[0]).ok_or_else(invalid)?;
    let tab = row
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(invalid)?;
    if &row[tab + 1..] != path.as_str().as_bytes() {
        return Err(invalid());
    }
    let header = std::str::from_utf8(&row[..tab]).map_err(|_| invalid())?;
    let fields: Vec<_> = header.split(' ').collect();
    if fields.len() != 3 || !is_full_oid(fields[2]) {
        return Err(invalid());
    }
    Ok(Some(GitWorkspaceBaseEntry {
        mode: fields[0].into(),
        object_oid: fields[2].into(),
    }))
}

fn validate(
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
) -> Result<(), GitWorkspaceError> {
    workspace.revalidate_root()?;
    if workspace.binding() != &prepared.root_binding {
        return Err(GitWorkspaceError::RootBindingMismatch);
    }
    if !is_full_oid(&prepared.commit) {
        return Err(GitWorkspaceError::InvalidCommitOid);
    }
    reject_alternates(workspace)
}

fn arguments(prepared: &PreparedGitWorkspace, command: &[String]) -> Vec<String> {
    script_arguments(prepared, OBSERVE_GIT, command)
}

fn script_arguments(
    prepared: &PreparedGitWorkspace,
    script: &str,
    command: &[String],
) -> Vec<String> {
    let mut args = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("{GIT_SETUP}\n{script}"),
        "coding-changes".into(),
        object_format(&prepared.commit).into(),
        prepared.commit.clone(),
    ];
    args.extend(git_args().into_iter().skip(1));
    args.extend(policy_args(&prepared.policy));
    args.extend([
        format!("--attr-source={}", prepared.commit),
        "--literal-pathspecs".into(),
    ]);
    args.extend_from_slice(command);
    args
}

fn diff_arguments() -> Vec<String> {
    [
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=dirty",
        "--submodule=short",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn current_mode(
    workspace: &ManagedWorkspace,
    path: &WorkspaceRelativePathV1,
) -> Result<String, GitWorkspaceError> {
    let resolved = workspace.resolve_parent(path)?;
    let stat = rustix::fs::statat(
        &resolved.parent,
        resolved.leaf.as_str(),
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|error| crate::map_resolution_error("inspect change path", error))?;
    Ok(match rustix::fs::FileType::from_raw_mode(stat.st_mode) {
        rustix::fs::FileType::RegularFile if stat.st_mode & 0o111 != 0 => "100755",
        rustix::fs::FileType::RegularFile => "100644",
        rustix::fs::FileType::Symlink => "120000",
        rustix::fs::FileType::Directory => "040000",
        _ => "other",
    }
    .to_owned())
}

/// Inspect current files using a temporary H index and the captured conversion policy.
/// The original Git configuration, index, refs and object database are read-only.
pub fn list_git_workspace_changes(
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
    timeout: Duration,
    cancellation: &ProcessCancellation,
) -> Result<Vec<GitWorkspaceChange>, GitWorkspaceError> {
    validate(workspace, prepared)?;
    let budget = Budget {
        started: Instant::now(),
        timeout,
        cancellation,
    };
    let mut args = diff_arguments();
    args.extend([
        "--raw".into(),
        "--no-abbrev".into(),
        "-z".into(),
        prepared.commit.clone(),
        "--".into(),
    ]);
    let bytes = success(
        run(
            workspace,
            &[],
            &budget,
            "list changes",
            arguments(prepared, &args),
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            LIST_LIMIT,
        )?,
        "list changes",
    )?;
    let mut listed_bytes = bytes.len();
    let mut fields = bytes.split(|byte| *byte == 0);
    let mut result = BTreeMap::new();
    while let Some(header) = fields.next().filter(|header| !header.is_empty()) {
        let header =
            std::str::from_utf8(header).map_err(|_| GitWorkspaceError::InvalidGitOutput {
                stage: "list changes",
            })?;
        let parts: Vec<_> = header.strip_prefix(':').unwrap_or("").split(' ').collect();
        if parts.len() != 5 {
            return Err(GitWorkspaceError::InvalidGitOutput {
                stage: "list changes",
            });
        }
        let path = fields.next().ok_or(GitWorkspaceError::InvalidGitOutput {
            stage: "list changes",
        })?;
        let path = std::str::from_utf8(path)
            .map_err(|_| GitWorkspaceError::InvalidGitOutput {
                stage: "non-UTF-8 change path",
            })?
            .to_owned();
        result.insert(
            path.clone(),
            GitWorkspaceChange {
                path,
                status: parts[4].into(),
                old_mode: parts[0].into(),
                new_mode: parts[1].into(),
            },
        );
    }
    let args = [
        "ls-files",
        "--others",
        "--exclude-standard",
        "--exclude=/.git/",
        "-z",
        "--",
    ]
    .map(str::to_owned);
    let bytes = success(
        run(
            workspace,
            &[],
            &budget,
            "list new files",
            arguments(prepared, &args),
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            LIST_LIMIT,
        )?,
        "list new files",
    )?;
    listed_bytes += bytes.len();
    if listed_bytes > LIST_LIMIT {
        return Err(GitWorkspaceError::OutputIncomplete {
            stage: "list changes",
        });
    }
    for path in bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = std::str::from_utf8(path)
            .map_err(|_| GitWorkspaceError::InvalidGitOutput {
                stage: "non-UTF-8 change path",
            })?
            .to_owned();
        let relative = WorkspaceRelativePathV1::new(path.clone()).map_err(|_| {
            GitWorkspaceError::InvalidGitOutput {
                stage: "change path",
            }
        })?;
        crate::validate_policy_path(&relative)?;
        let mode = current_mode(workspace, &relative)?;
        result.insert(
            path.clone(),
            GitWorkspaceChange {
                path,
                status: "A".into(),
                old_mode: "000000".into(),
                new_mode: mode,
            },
        );
    }
    // Git's untracked enumeration omits FIFO/socket/device entries. Inspect only
    // their metadata, then apply the same worktree ignore rules before reporting.
    let special = special_files(workspace, prepared, &budget, listed_bytes)?;
    for path in special {
        let path = std::str::from_utf8(&path)
            .map_err(|_| GitWorkspaceError::InvalidGitOutput {
                stage: "special file path",
            })?
            .strip_prefix("./")
            .ok_or(GitWorkspaceError::InvalidGitOutput {
                stage: "special file path",
            })?;
        if let Some(entry) = result.get_mut(path) {
            entry.new_mode = "other".into();
            entry.status = "T".into();
            continue;
        }
        result.insert(
            path.into(),
            GitWorkspaceChange {
                path: path.into(),
                status: "A".into(),
                old_mode: "000000".into(),
                new_mode: "other".into(),
            },
        );
    }
    Ok(result.into_values().collect())
}

// With -z -v -n, check-ignore emits four NUL-delimited fields per path:
// source, line, pattern, path. An empty or negated pattern includes the path.
// The temporary H index keeps tracked paths visible even under ignore rules.
#[derive(Default)]
struct SpecialFileCapture {
    field: usize,
    partial_record: bool,
    pattern_started: bool,
    ignored: bool,
    path: Vec<u8>,
    paths: Vec<Vec<u8>>,
    listed_bytes: usize,
    overflow: bool,
}

impl SpecialFileCapture {
    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.overflow {
                return;
            }
            self.partial_record = true;
            if byte == 0 {
                if self.field == 3 {
                    if !self.ignored {
                        self.listed_bytes += self.path.len() + 1;
                        if self.listed_bytes > LIST_LIMIT {
                            self.overflow = true;
                            return;
                        }
                        self.paths.push(std::mem::take(&mut self.path));
                    }
                    self.pattern_started = false;
                    self.ignored = false;
                    self.partial_record = false;
                }
                self.field = (self.field + 1) % 4;
            } else if self.field == 2 && !self.pattern_started {
                self.pattern_started = true;
                self.ignored = byte != b'!';
            } else if self.field == 3 && !self.ignored {
                if self.listed_bytes + self.path.len() >= LIST_LIMIT {
                    self.overflow = true;
                    return;
                }
                self.path.push(byte);
            }
        }
    }
}

fn special_files(
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
    budget: &Budget<'_>,
    listed_bytes: usize,
) -> Result<Vec<Vec<u8>>, GitWorkspaceError> {
    const STAGE: &str = "classify special files";
    let args = [
        "--no-literal-pathspecs",
        "check-ignore",
        "--stdin",
        "-z",
        "--verbose",
        "--non-matching",
    ]
    .map(str::to_owned);
    let intent = intent(
        script_arguments(prepared, CLASSIFY_SPECIAL_FILES, &args),
        ProcessStdin::Null,
        ProcessFilesystemScope::WorkspaceReadOnly,
        SMALL_OUTPUT_LIMIT,
        budget.remaining(STAGE)?,
    );
    let captured = Arc::new(Mutex::new(SpecialFileCapture {
        listed_bytes,
        ..Default::default()
    }));
    let sink = Arc::clone(&captured);
    let roots = [workspace];
    let sources = ProcessExecutionSources::new(&roots, &[], workspace.binding().workspace_id());
    let output = workspace
        .execute_process_with_sources(
            &intent,
            ProcessSandboxLevel::Strong,
            budget.cancellation,
            &sources,
            move |chunk: ProcessOutputChunk| {
                if chunk.stream == ProcessOutputStream::Stdout {
                    sink.lock().unwrap().push(&chunk.bytes);
                }
            },
        )
        .map_err(|error| process_error(STAGE, error))?;
    match output.termination() {
        ProcessTermination::Cancelled => return Err(GitWorkspaceError::Cancelled { stage: STAGE }),
        ProcessTermination::TimedOut => return Err(GitWorkspaceError::TimedOut { stage: STAGE }),
        ProcessTermination::Exited { code: Some(0) } => {}
        _ => {
            success(output, STAGE)?;
            unreachable!("success rejects nonzero exits");
        }
    }
    // The preview can truncate ignored names; the callback consumes the full
    // stream. Only included paths count against the manifest's byte budget.
    let mut captured = captured.lock().unwrap();
    if output.stdout_capture_end() != ProcessCaptureEnd::Eof
        || output.stderr_capture_end() != ProcessCaptureEnd::Eof
        || captured.overflow
    {
        return Err(GitWorkspaceError::OutputIncomplete { stage: STAGE });
    }
    if captured.partial_record {
        return Err(GitWorkspaceError::InvalidGitOutput { stage: STAGE });
    }
    Ok(std::mem::take(&mut captured.paths))
}

/// Stream a selected diff to the existing paged-output consumer. Success requires EOF.
/// `change` must come from this invocation's current listing, not model arguments.
pub fn read_git_workspace_change(
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
    change: &GitWorkspaceChange,
    timeout: Duration,
    cancellation: &ProcessCancellation,
    on_stdout: impl Fn(Vec<u8>) + Send + Sync + 'static,
) -> Result<(), GitWorkspaceError> {
    validate(workspace, prepared)?;
    let path = WorkspaceRelativePathV1::new(change.path.clone()).map_err(|_| {
        GitWorkspaceError::InvalidGitOutput {
            stage: "change path",
        }
    })?;
    crate::validate_policy_path(&path)?;
    let budget = Budget {
        started: Instant::now(),
        timeout,
        cancellation,
    };
    if change.new_mode != "000000" {
        let mode = current_mode(workspace, &path)?;
        if !matches!(mode.as_str(), "100644" | "100755" | "120000") {
            return Err(GitWorkspaceError::UnsupportedTreeEntry {
                path: change.path.as_bytes().to_vec(),
                mode: mode.into_bytes(),
            });
        }
    }
    reject_filters(
        workspace,
        &budget,
        &prepared.commit,
        &prepared.policy,
        &[change.path.as_bytes()],
    )?;
    let mut args = diff_arguments();
    let new_file = change.old_mode == "000000";
    if new_file {
        args.extend([
            "--no-index".into(),
            "--".into(),
            "/dev/null".into(),
            change.path.clone(),
        ]);
    } else {
        args.extend([prepared.commit.clone(), "--".into(), change.path.clone()]);
    }
    let intent = intent(
        arguments(prepared, &args),
        ProcessStdin::Null,
        ProcessFilesystemScope::WorkspaceReadOnly,
        SMALL_OUTPUT_LIMIT,
        budget.remaining("read change")?,
    );
    let roots = [workspace];
    let sources = ProcessExecutionSources::new(&roots, &[], workspace.binding().workspace_id());
    let output = workspace
        .execute_process_with_sources(
            &intent,
            ProcessSandboxLevel::Strong,
            cancellation,
            &sources,
            move |chunk: ProcessOutputChunk| {
                if chunk.stream == ProcessOutputStream::Stdout {
                    on_stdout(chunk.bytes);
                }
            },
        )
        .map_err(|error| process_error("read change", error))?;
    match output.termination() {
        ProcessTermination::Cancelled => {
            return Err(GitWorkspaceError::Cancelled {
                stage: "read change",
            });
        }
        ProcessTermination::TimedOut => {
            return Err(GitWorkspaceError::TimedOut {
                stage: "read change",
            });
        }
        ProcessTermination::Exited { code: Some(0) } => {}
        ProcessTermination::Exited { code: Some(1) } if new_file => {}
        _ => {
            success(output, "read change")?;
            return Ok(());
        }
    }
    if output.stdout_capture_end() != ProcessCaptureEnd::Eof
        || output.stderr_capture_end() != ProcessCaptureEnd::Eof
    {
        return Err(GitWorkspaceError::OutputIncomplete {
            stage: "read change",
        });
    }
    Ok(())
}
