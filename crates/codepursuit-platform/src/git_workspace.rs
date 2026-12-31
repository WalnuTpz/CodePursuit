//! Preparation of a self-contained Git workspace at an explicit commit.
//!
//! The caller owns an already allocated, empty staging root. A successful result
//! identifies that root before any publication; failures leave it in place for
//! the owner to reconcile or remove. No task state is inferred here.

use crate::{
    MAX_PROCESS_STDIN_BYTES, ManagedWorkspace, ProcessCancellation, ProcessCaptureEnd,
    ProcessExecutionError, ProcessExecutionSources, ProcessFilesystemScope, ProcessIntent,
    ProcessNetworkPolicy, ProcessOutput, ProcessSandboxLevel, ProcessStdin, ProcessTermination,
    ReferenceDirectory, WorkspaceFsError,
};
use codepursuit_core::{
    IntentDigest, MAX_MANAGED_BLOB_BYTES, WorkspaceRelativePathV1, WorkspaceRootBindingV1,
};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fsync, openat2, statat};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

mod changes;
pub use changes::{
    GitWorkspaceBaseEntry, GitWorkspaceChange, list_git_workspace_changes,
    read_git_workspace_base_entry, read_git_workspace_change,
};

// Git's output is untrusted input. Large trees or attribute expansions fail
// explicitly rather than being accepted after the executor truncates them.
const TREE_OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
const ATTRIBUTE_OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
const SMALL_OUTPUT_LIMIT: usize = 64 * 1024;
const SESSION_LINE_LIMIT: usize = 16 * 1024;
const GIT: &str = "/usr/bin/git";
const PACK_GIT: &str = r#"
{
    /usr/bin/git -C "$1" -c core.hooksPath=/dev/null -c core.fsmonitor=false pack-objects --quiet --revs --stdout --no-sparse --no-reuse-object --missing=error
    printf '%s\n' "$?" >/tmp/codepursuit-pack-status
} | /usr/bin/git -C /workspace -c core.hooksPath=/dev/null index-pack --stdin
index_status=$?
if ! IFS= read -r pack_status </tmp/codepursuit-pack-status; then
    printf '%s\n' 'pack-objects did not report its exit status' >&2
    exit 1
fi
if [ "$pack_status" -ne 0 ]; then
    printf 'pack-objects exited %s\n' "$pack_status" >&2
    exit "$pack_status"
fi
if [ "$index_status" -ne 0 ]; then
    printf 'index-pack exited %s\n' "$index_status" >&2
    exit "$index_status"
fi
exit 0
"#;
const ISOLATED_GIT: &str = r#"
set -e
/usr/bin/git init --quiet --template=/tmp/codepursuit-home --object-format="$1" /tmp/codepursuit-git
shift
export GIT_OBJECT_DIRECTORY=/workspace/.git/objects
exec /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/workspace "$@"
"#;
// Only the filter state is under test. The temporary info attributes suppress
// other conversions of the selected input blob without overriding H's filter.
const PROBE_FILTER_GIT: &str = r#"
set -e
/usr/bin/git init --quiet --template=/tmp/codepursuit-home --object-format="$1" /tmp/codepursuit-git
shift
/usr/bin/mkdir -p /tmp/codepursuit-git/.git/info
printf '* -text -ident !eol !working-tree-encoding -crlf\n' >/tmp/codepursuit-git/.git/info/attributes
export GIT_OBJECT_DIRECTORY=/workspace/.git/objects
exec /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/workspace "$@" >/dev/null
"#;
// The FIFOs exist before Git or P0 can fill /tmp. Each collector retains a
// bounded stderr prefix, drains the remainder, and reports the command status.
const NORMALIZE_GIT: &str = r#"
umask 077
exec 3>&1
stderr_fifo=/tmp/codepursuit-normalize-stderr
status_fifo=/tmp/codepursuit-normalize-status
setup_error=$(/usr/bin/mkfifo "$stderr_fifo" "$status_fifo" 2>&1)
setup_status=$?
if [ "$setup_status" -ne 0 ]; then
    setup_size=${#setup_error}
    setup_hex=$(printf '%s' "$setup_error" | /usr/bin/head -c 4096 | /usr/bin/od -An -v -tx1 | /usr/bin/tr -d '[:space:]')
    printf 'FIFO_ERROR %s %s %s\n' "$setup_status" "$setup_size" "$setup_hex" >&3
    exit "$setup_status"
fi
run_stage() {
    tag="$1"
    shift
    (
        {
            diagnostic=$(/usr/bin/head -c 4096 | /usr/bin/od -An -v -tx1 | /usr/bin/tr -d '[:space:]')
            omitted=$(/usr/bin/wc -c)
        } < "$stderr_fifo"
        IFS= read -r command_status < "$status_fifo" || exit 1
        if [ "$command_status" -ne 0 ]; then
            size=$(( ${#diagnostic} / 2 + omitted ))
            printf '%s %s %s %s\n' "$tag" "$command_status" "$size" "$diagnostic" >&3
        fi
    ) &
    collector=$!
    "$@" 2>"$stderr_fifo"
    command_status=$?
    printf '%s\n' "$command_status" > "$status_fifo"
    wait "$collector"
    collector_status=$?
    if [ "$collector_status" -ne 0 ]; then
        message=$(printf 'collector exited %s after %s exited %s' "$collector_status" "$tag" "$command_status")
        encoded=$(printf '%s' "$message" | /usr/bin/od -An -v -tx1 | /usr/bin/tr -d '[:space:]')
        printf 'COLLECTOR_ERROR %s %s %s\n' "$collector_status" "${#message}" "$encoded" >&3
        return "$collector_status"
    fi
    return "$command_status"
}
run_stage INIT_ERROR /usr/bin/git init --quiet --template=/tmp/codepursuit-home --object-format="$1" /tmp/codepursuit-git || exit "$?"
length="$2"
path="$3"
parent="$4"
commit="$5"
shift 5
run_stage DIRECTORY_ERROR /usr/bin/mkdir -p -- "/tmp/codepursuit-input/$parent" || exit "$?"
cd_input() { cd /tmp/codepursuit-input; }
run_stage DIRECTORY_ERROR cd_input || exit "$?"
export GIT_ALTERNATE_OBJECT_DIRECTORIES=/workspace/.git/objects
run_stage READ_TREE_ERROR /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/tmp/codepursuit-input "$@" read-tree "$commit" || exit "$?"
printf 'READY\n'
write_input() { /usr/bin/head -c "$length" > "$path"; }
run_stage INPUT_ERROR write_input || exit "$?"
actual=$(run_stage INPUT_STAT_ERROR /usr/bin/stat -c %s -- "$path") || exit "$?"
if [ "$actual" != "$length" ]; then
    printf 'SHORT_INPUT %s %s\n' "$length" "$actual"
    exit 1
fi
run_stage UPDATE_INDEX_ERROR /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/tmp/codepursuit-input "$@" update-index --add -- "$path" || exit "$?"
result=$(run_stage LIST_INDEX_ERROR /usr/bin/git --git-dir=/tmp/codepursuit-git/.git --work-tree=/tmp/codepursuit-input "$@" ls-files --error-unmatch --format='%(objectname)' -- "$path") || exit "$?"
printf 'OK %s\n' "$result"
"#;

/// The source's effective conversion settings, captured before preparation.
/// System and global configuration are disabled when those settings are read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMaterializationPolicy {
    pub autocrlf: String,
    pub eol: String,
    pub safecrlf: String,
    pub check_roundtrip_encoding: String,
}

/// The root identity and interpretation to persist before publishing the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedGitWorkspace {
    pub root_binding: WorkspaceRootBindingV1,
    pub commit: String,
    pub policy: GitMaterializationPolicy,
}

#[derive(Debug)]
pub enum GitWorkspaceError {
    InvalidCommitOid,
    NonEmptyStagingRoot,
    RootBindingMismatch,
    UnsupportedPromisorSource,
    InvalidConfiguration {
        key: &'static str,
        value: Vec<u8>,
    },
    UnsupportedTreeEntry {
        path: Vec<u8>,
        mode: Vec<u8>,
    },
    ExternalFilter {
        path: Vec<u8>,
        value: Vec<u8>,
    },
    UnsupportedAttributePath {
        path: Vec<u8>,
    },
    Alternates {
        path: &'static str,
    },
    InputTooLarge {
        size: usize,
        maximum: usize,
    },
    Cancelled {
        stage: &'static str,
    },
    TimedOut {
        stage: &'static str,
    },
    Workspace(WorkspaceFsError),
    Process {
        stage: &'static str,
        source: ProcessExecutionError,
    },
    Cleanup {
        operation: Option<Box<GitWorkspaceError>>,
        source: ProcessExecutionError,
    },
    Git {
        stage: &'static str,
        code: Option<i32>,
        stderr: Vec<u8>,
        omitted_bytes: usize,
    },
    OutputIncomplete {
        stage: &'static str,
    },
    InvalidGitOutput {
        stage: &'static str,
    },
}

impl fmt::Display for GitWorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCommitOid => write!(f, "expected a full Git commit object ID"),
            Self::NonEmptyStagingRoot => write!(f, "Git staging root is not empty"),
            Self::RootBindingMismatch => {
                write!(f, "Git workspace root does not match the prepared binding")
            }
            Self::UnsupportedPromisorSource => {
                write!(f, "Git source with a promisor remote is not supported")
            }
            Self::InvalidConfiguration { key, value } => write!(
                f,
                "unsupported Git {key} value {:?}",
                String::from_utf8_lossy(value)
            ),
            Self::UnsupportedTreeEntry { path, mode } => write!(
                f,
                "unsupported Git tree entry {:?} with mode {:?}",
                String::from_utf8_lossy(path),
                String::from_utf8_lossy(mode)
            ),
            Self::ExternalFilter { path, value } => write!(
                f,
                "Git filter attribute {:?} is not supported for {:?}",
                String::from_utf8_lossy(value),
                String::from_utf8_lossy(path)
            ),
            Self::UnsupportedAttributePath { path } => write!(
                f,
                "Git filter state cannot be queried for a non-UTF-8 path {:?}",
                String::from_utf8_lossy(path)
            ),
            Self::Alternates { path } => {
                write!(f, "Git object alternates are not supported: {path}")
            }
            Self::InputTooLarge { size, maximum } => {
                write!(f, "Git input is {size} bytes; limit is {maximum} bytes")
            }
            Self::Cancelled { stage } => write!(f, "Git workspace {stage} was cancelled"),
            Self::TimedOut { stage } => write!(f, "Git workspace {stage} timed out"),
            Self::Workspace(error) => write!(f, "Git workspace root: {error}"),
            Self::Process { stage, source } => write!(f, "Git workspace {stage}: {source}"),
            Self::Cleanup { operation, source } => {
                write!(f, "Git normalize process cleanup failed: {source}")?;
                if let Some(operation) = operation {
                    write!(f, "; original operation: {operation}")?;
                }
                Ok(())
            }
            Self::Git {
                stage,
                code,
                stderr,
                omitted_bytes,
            } => write!(
                f,
                "Git workspace {stage} failed (exit {code:?}, {omitted_bytes} stderr bytes omitted): {}",
                String::from_utf8_lossy(stderr)
            ),
            Self::OutputIncomplete { stage } => {
                write!(f, "Git workspace {stage} output was incomplete")
            }
            Self::InvalidGitOutput { stage } => {
                write!(f, "Git workspace {stage} returned invalid output")
            }
        }
    }
}

impl Error for GitWorkspaceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(error) => Some(error),
            Self::Process { source, .. } => Some(source),
            Self::Cleanup { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<WorkspaceFsError> for GitWorkspaceError {
    fn from(error: WorkspaceFsError) -> Self {
        Self::Workspace(error)
    }
}

struct Budget<'a> {
    started: Instant,
    timeout: Duration,
    cancellation: &'a ProcessCancellation,
}

impl Budget<'_> {
    fn remaining(&self, stage: &'static str) -> Result<Duration, GitWorkspaceError> {
        if self.cancellation.is_cancelled() {
            return Err(GitWorkspaceError::Cancelled { stage });
        }
        let remaining = self.timeout.saturating_sub(self.started.elapsed());
        if remaining.is_zero() {
            return Err(GitWorkspaceError::TimedOut { stage });
        }
        Ok(remaining)
    }
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HOME".into(), "/tmp/codepursuit-home".into()),
        ("LC_ALL".into(), "C".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
        ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_GRAFT_FILE".into(), "/dev/null".into()),
        ("GIT_SHALLOW_FILE".into(), "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
    ])
}

fn intent(
    argv: Vec<String>,
    stdin: ProcessStdin,
    scope: ProcessFilesystemScope,
    limit: usize,
    timeout: Duration,
) -> ProcessIntent {
    let mut hasher = Sha256::new();
    hasher.update(b"codepursuit-git-workspace-v1\0");
    for argument in &argv {
        hasher.update((argument.len() as u64).to_be_bytes());
        hasher.update(argument.as_bytes());
    }
    if let ProcessStdin::Bytes(bytes) = &stdin {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    ProcessIntent {
        intent_digest: IntentDigest::new(format!("sha256:{:x}", hasher.finalize()))
            .expect("a digest is non-empty"),
        argv,
        cwd: None,
        environment: environment(),
        stdin,
        capture_limit_bytes: limit,
        timeout,
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: scope,
    }
}

fn process_error(stage: &'static str, error: ProcessExecutionError) -> GitWorkspaceError {
    match error {
        ProcessExecutionError::CancelledBeforeStart
        | ProcessExecutionError::TerminalWriteCancelled
        | ProcessExecutionError::SessionTerminated(ProcessTermination::Cancelled) => {
            GitWorkspaceError::Cancelled { stage }
        }
        ProcessExecutionError::TerminalWriteTimedOut
        | ProcessExecutionError::SessionTerminated(ProcessTermination::TimedOut) => {
            GitWorkspaceError::TimedOut { stage }
        }
        source => GitWorkspaceError::Process { stage, source },
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    workspace: &ManagedWorkspace,
    references: &[ReferenceDirectory],
    budget: &Budget<'_>,
    stage: &'static str,
    argv: Vec<String>,
    stdin: ProcessStdin,
    scope: ProcessFilesystemScope,
    limit: usize,
) -> Result<ProcessOutput, GitWorkspaceError> {
    let intent = intent(argv, stdin, scope, limit, budget.remaining(stage)?);
    let roots = [workspace];
    let sources =
        ProcessExecutionSources::new(&roots, references, workspace.binding().workspace_id());
    let output = workspace
        .execute_process_with_sources(
            &intent,
            ProcessSandboxLevel::Strong,
            budget.cancellation,
            &sources,
            |_| {},
        )
        .map_err(|error| process_error(stage, error))?;
    match output.termination() {
        ProcessTermination::Cancelled => return Err(GitWorkspaceError::Cancelled { stage }),
        ProcessTermination::TimedOut => return Err(GitWorkspaceError::TimedOut { stage }),
        ProcessTermination::Exited { .. } => {}
    }
    if output.stdout_capture_end() != ProcessCaptureEnd::Eof
        || output.stderr_capture_end() != ProcessCaptureEnd::Eof
    {
        return Err(GitWorkspaceError::OutputIncomplete { stage });
    }
    Ok(output)
}

fn success(output: ProcessOutput, stage: &'static str) -> Result<Vec<u8>, GitWorkspaceError> {
    if output.termination() != (ProcessTermination::Exited { code: Some(0) }) {
        let ProcessTermination::Exited { code } = output.termination() else {
            unreachable!()
        };
        return Err(GitWorkspaceError::Git {
            stage,
            code,
            stderr: output.stderr().bytes().to_vec(),
            omitted_bytes: output.stderr().omitted_bytes(),
        });
    }
    if output.stdout().was_truncated() {
        return Err(GitWorkspaceError::OutputIncomplete { stage });
    }
    Ok(output.stdout().bytes().to_vec())
}

fn git_args() -> Vec<String> {
    [
        GIT,
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn policy_args(policy: &GitMaterializationPolicy) -> Vec<String> {
    [
        format!("core.autocrlf={}", policy.autocrlf),
        format!("core.eol={}", policy.eol),
        format!("core.safecrlf={}", policy.safecrlf),
        format!(
            "core.checkRoundtripEncoding={}",
            policy.check_roundtrip_encoding
        ),
    ]
    .into_iter()
    .flat_map(|value| ["-c".to_owned(), value])
    .collect()
}

fn isolated_args(
    commit: &str,
    policy: &GitMaterializationPolicy,
    command: &[String],
) -> Vec<String> {
    let mut argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        ISOLATED_GIT.into(),
        "codepursuit-git".into(),
        object_format(commit).into(),
    ];
    argv.extend(git_args().into_iter().skip(1));
    argv.extend(policy_args(policy));
    argv.push(format!("--attr-source={commit}"));
    argv.extend_from_slice(command);
    argv
}

fn object_format(oid: &str) -> &'static str {
    if oid.len() == 64 { "sha256" } else { "sha1" }
}

fn is_full_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_oid(
    bytes: &[u8],
    expected_length: usize,
    stage: &'static str,
) -> Result<String, GitWorkspaceError> {
    let value =
        std::str::from_utf8(bytes).map_err(|_| GitWorkspaceError::InvalidGitOutput { stage })?;
    let value = value
        .strip_suffix('\n')
        .ok_or(GitWorkspaceError::InvalidGitOutput { stage })?;
    if value.len() != expected_length
        || !is_full_oid(value)
        || value.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return Err(GitWorkspaceError::InvalidGitOutput { stage });
    }
    Ok(value.to_owned())
}

fn source_config(
    staging: &ManagedWorkspace,
    source: &ReferenceDirectory,
    budget: &Budget<'_>,
    key: &'static str,
) -> Result<Option<Vec<u8>>, GitWorkspaceError> {
    config_value(
        staging,
        std::slice::from_ref(source),
        &format!("/references/{}", source.id()),
        budget,
        key,
        false,
    )
}

fn config_value(
    workspace: &ManagedWorkspace,
    references: &[ReferenceDirectory],
    source_path: &str,
    budget: &Budget<'_>,
    key: &'static str,
    boolean: bool,
) -> Result<Option<Vec<u8>>, GitWorkspaceError> {
    let mut argv = git_args();
    argv.extend([
        "-C".into(),
        source_path.into(),
        "config".into(),
        "--null".into(),
    ]);
    if boolean {
        argv.push("--type=bool".into());
    }
    argv.extend(["--get".into(), key.into()]);
    let output = run(
        workspace,
        references,
        budget,
        "read source configuration",
        argv,
        ProcessStdin::Null,
        ProcessFilesystemScope::WorkspaceReadOnly,
        SMALL_OUTPUT_LIMIT,
    )?;
    if output.termination() == (ProcessTermination::Exited { code: Some(1) }) {
        return Ok(None);
    }
    let mut value = success(output, "read source configuration")?;
    if value.pop() != Some(0) || value.contains(&0) {
        return Err(GitWorkspaceError::InvalidGitOutput {
            stage: "read source configuration",
        });
    }
    Ok(Some(value))
}

fn validate_source(
    staging: &ManagedWorkspace,
    source: &ReferenceDirectory,
    budget: &Budget<'_>,
    commit: &str,
) -> Result<String, GitWorkspaceError> {
    // Git 2.43 may lazily fetch missing promisor objects even with
    // --missing=error. Reject configured promisor sources before asking Git
    // to resolve any object, independently of GIT_NO_LAZY_FETCH support.
    if source_config(staging, source, budget, "extensions.partialClone")?.is_some() {
        return Err(GitWorkspaceError::UnsupportedPromisorSource);
    }
    let mut promisor = git_args();
    promisor.extend([
        "-C".into(),
        format!("/references/{}", source.id()),
        "config".into(),
        "--null".into(),
        "--bool".into(),
        "--get-regexp".into(),
        r"^remote\..*\.promisor$".into(),
    ]);
    let output = run(
        staging,
        std::slice::from_ref(source),
        budget,
        "inspect source promisor configuration",
        promisor,
        ProcessStdin::Null,
        ProcessFilesystemScope::WorkspaceReadOnly,
        SMALL_OUTPUT_LIMIT,
    )?;
    if output.termination() != (ProcessTermination::Exited { code: Some(1) }) {
        let values = success(output, "inspect source promisor configuration")?;
        if values.last() != Some(&0) {
            return Err(GitWorkspaceError::InvalidGitOutput {
                stage: "inspect source promisor configuration",
            });
        }
        for entry in values
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let value = entry
                .rsplit(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            match value {
                b"true" => return Err(GitWorkspaceError::UnsupportedPromisorSource),
                b"false" => {}
                _ => {
                    return Err(GitWorkspaceError::InvalidGitOutput {
                        stage: "inspect source promisor configuration",
                    });
                }
            }
        }
    }
    let source_path = format!("/references/{}", source.id());
    let mut format_args = git_args();
    format_args.extend([
        "-C".into(),
        source_path.clone(),
        "rev-parse".into(),
        "--show-object-format".into(),
    ]);
    let value = success(
        run(
            staging,
            std::slice::from_ref(source),
            budget,
            "inspect source object format",
            format_args,
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            SMALL_OUTPUT_LIMIT,
        )?,
        "inspect source object format",
    )?;
    if value != format!("{}\n", object_format(commit)).as_bytes() {
        return Err(if value == b"sha1\n" || value == b"sha256\n" {
            GitWorkspaceError::InvalidCommitOid
        } else {
            GitWorkspaceError::InvalidGitOutput {
                stage: "inspect source object format",
            }
        });
    }
    let mut resolve = git_args();
    resolve.extend([
        "-C".into(),
        source_path,
        "rev-parse".into(),
        "--verify".into(),
        format!("{commit}^{{commit}}"),
    ]);
    let resolved = parse_oid(
        &success(
            run(
                staging,
                std::slice::from_ref(source),
                budget,
                "resolve commit",
                resolve,
                ProcessStdin::Null,
                ProcessFilesystemScope::WorkspaceReadOnly,
                SMALL_OUTPUT_LIMIT,
            )?,
            "resolve commit",
        )?,
        commit.len(),
        "resolve commit",
    )?;
    if !resolved.eq_ignore_ascii_case(commit) {
        return Err(GitWorkspaceError::InvalidCommitOid);
    }
    Ok(resolved)
}

fn read_setting(
    source: &ReferenceDirectory,
    budget: &Budget<'_>,
    key: &'static str,
    default: &str,
) -> Result<String, GitWorkspaceError> {
    let Some(bytes) = config_value(source.reader(), &[], "/workspace", budget, key, false)? else {
        return Ok(default.to_owned());
    };
    String::from_utf8(bytes).map_err(|error| GitWorkspaceError::InvalidConfiguration {
        key,
        value: error.into_bytes(),
    })
}

fn read_boolean_or_special(
    source: &ReferenceDirectory,
    budget: &Budget<'_>,
    key: &'static str,
    special: &'static str,
) -> Result<String, GitWorkspaceError> {
    let Some(raw) = config_value(source.reader(), &[], "/workspace", budget, key, false)? else {
        return Ok("false".to_owned());
    };
    if raw.eq_ignore_ascii_case(special.as_bytes()) {
        return Ok(special.to_owned());
    }
    let value = config_value(source.reader(), &[], "/workspace", budget, key, true)?.ok_or(
        GitWorkspaceError::InvalidGitOutput {
            stage: "read typed source configuration",
        },
    )?;
    match value.as_slice() {
        b"true" => Ok("true".to_owned()),
        b"false" => Ok("false".to_owned()),
        _ => Err(GitWorkspaceError::InvalidGitOutput {
            stage: "read typed source configuration",
        }),
    }
}

fn capture_policy(
    source: &ReferenceDirectory,
    budget: &Budget<'_>,
) -> Result<GitMaterializationPolicy, GitWorkspaceError> {
    let autocrlf = read_boolean_or_special(source, budget, "core.autocrlf", "input")?;
    let eol = read_setting(source, budget, "core.eol", "native")?;
    let eol = if eol.eq_ignore_ascii_case("native") || eol.eq_ignore_ascii_case("lf") {
        "lf"
    } else if eol.eq_ignore_ascii_case("crlf") {
        "crlf"
    } else {
        return Err(GitWorkspaceError::InvalidConfiguration {
            key: "core.eol",
            value: eol.into_bytes(),
        });
    };
    let safecrlf = read_boolean_or_special(source, budget, "core.safecrlf", "warn")?;
    let check_roundtrip_encoding =
        read_setting(source, budget, "core.checkRoundtripEncoding", "SHIFT-JIS")?;
    Ok(GitMaterializationPolicy {
        autocrlf,
        eol: eol.into(),
        safecrlf,
        check_roundtrip_encoding,
    })
}

/// Capture the source's conversion policy through a Strong read-only mount.
/// Callers can bind this value to approval and later use it for preparation.
pub fn capture_git_materialization_policy(
    source: &ReferenceDirectory,
    timeout: Duration,
    cancellation: &ProcessCancellation,
) -> Result<GitMaterializationPolicy, GitWorkspaceError> {
    let budget = Budget {
        started: Instant::now(),
        timeout,
        cancellation,
    };
    budget.remaining("capture policy")?;
    let mut repository = git_args();
    repository.extend(["rev-parse".into(), "--git-dir".into()]);
    success(
        run(
            source.reader(),
            &[],
            &budget,
            "open source repository",
            repository,
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            SMALL_OUTPUT_LIMIT,
        )?,
        "open source repository",
    )?;
    let policy = capture_policy(source, &budget)?;
    budget.remaining("complete policy capture")?;
    Ok(policy)
}

fn reject_alternates(staging: &ManagedWorkspace) -> Result<(), GitWorkspaceError> {
    for path in [
        ".git/objects/info/alternates",
        ".git/objects/info/http-alternates",
    ] {
        match openat2(
            &staging.root,
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            crate::SAFE_RESOLVE,
        ) {
            Ok(_) => return Err(GitWorkspaceError::Alternates { path }),
            Err(Errno::NOENT) => {}
            Err(error) => {
                return Err(GitWorkspaceError::Workspace(crate::map_resolution_error(
                    "inspect Git alternates",
                    error,
                )));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct CheckoutEntry<'a> {
    path: &'a [u8],
    symlink: bool,
}

fn open_sync_entry(
    directory: &File,
    name: &[u8],
    is_directory: bool,
    operation: &'static str,
) -> Result<File, GitWorkspaceError> {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    if is_directory {
        flags |= OFlags::DIRECTORY;
    }
    Ok(openat2(
        directory,
        OsStr::from_bytes(name),
        flags,
        Mode::empty(),
        crate::SAFE_RESOLVE,
    )
    .map_err(|error| crate::syscall(operation, error))?
    .into())
}

fn open_checkout_directory(
    root: &File,
    path: &[u8],
    budget: &Budget<'_>,
) -> Result<File, GitWorkspaceError> {
    let mut components = path.split(|byte| *byte == b'/');
    budget.remaining("sync checkout")?;
    let mut directory = open_sync_entry(
        root,
        components.next().expect("split has a first component"),
        true,
        "open Git checkout directory",
    )?;
    for component in components {
        budget.remaining("sync checkout")?;
        directory = open_sync_entry(&directory, component, true, "open Git checkout directory")?;
    }
    Ok(directory)
}

fn sync_checkout_entries(
    root: &File,
    entries: &[CheckoutEntry<'_>],
    budget: &Budget<'_>,
) -> Result<(), GitWorkspaceError> {
    let mut directories = BTreeSet::new();
    for entry in entries {
        budget.remaining("sync checkout")?;
        let mut last_slash = None;
        for (index, byte) in entry.path.iter().enumerate() {
            if *byte == b'/' {
                directories.insert(&entry.path[..index]);
                last_slash = Some(index);
            }
        }
        if entry.symlink {
            continue;
        }
        let (parent, name) = if let Some(index) = last_slash {
            (
                Some(open_checkout_directory(root, &entry.path[..index], budget)?),
                &entry.path[index + 1..],
            )
        } else {
            (None, entry.path)
        };
        let file = open_sync_entry(
            parent.as_ref().unwrap_or(root),
            name,
            false,
            "open Git checkout file",
        )?;
        budget.remaining("sync checkout")?;
        fsync(&file).map_err(|error| crate::syscall("sync Git checkout file", error))?;
    }
    // A directory's raw path is a prefix of every descendant, so reversing
    // the order syncs each child before its parent. Root is synced last.
    for path in directories.into_iter().rev() {
        let directory = open_checkout_directory(root, path, budget)?;
        budget.remaining("sync checkout")?;
        fsync(&directory).map_err(|error| crate::syscall("sync Git checkout directory", error))?;
    }
    Ok(())
}

// Git generated these files in the private staging repository. Their names are
// not in H, so enumerate metadata without following links or reading contents.
fn sync_git_metadata(directory: &File, budget: &Budget<'_>) -> Result<(), GitWorkspaceError> {
    budget.remaining("sync Git metadata")?;
    let mut entries = Dir::read_from(directory)
        .map_err(|error| crate::syscall("open Git metadata directory stream", error))?;
    loop {
        budget.remaining("sync Git metadata")?;
        let Some(entry) = entries.next() else {
            break;
        };
        let entry = entry.map_err(|error| crate::syscall("read Git metadata directory", error))?;
        let name = entry.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        let file_type = match entry.file_type() {
            FileType::Unknown => {
                let stat = statat(
                    directory,
                    OsStr::from_bytes(name),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .map_err(|error| crate::syscall("stat Git metadata entry", error))?;
                FileType::from_raw_mode(stat.st_mode)
            }
            file_type => file_type,
        };
        match file_type {
            FileType::Directory => {
                let child = open_sync_entry(directory, name, true, "open Git metadata directory")?;
                sync_git_metadata(&child, budget)?;
            }
            FileType::RegularFile => {
                let file = open_sync_entry(directory, name, false, "open Git metadata file")?;
                budget.remaining("sync Git metadata")?;
                fsync(&file).map_err(|error| crate::syscall("sync Git metadata file", error))?;
            }
            FileType::Symlink => {}
            _ => return Err(WorkspaceFsError::UnsafeFileType.into()),
        }
    }
    budget.remaining("sync Git metadata")?;
    fsync(directory).map_err(|error| crate::syscall("sync Git metadata directory", error))?;
    Ok(())
}

fn sync_prepared_root(
    root: &File,
    entries: &[CheckoutEntry<'_>],
    budget: &Budget<'_>,
) -> Result<(), GitWorkspaceError> {
    budget.remaining("sync checkout")?;
    sync_checkout_entries(root, entries, budget)?;
    budget.remaining("sync Git metadata")?;
    let metadata = open_sync_entry(root, b".git", true, "open Git metadata root")?;
    sync_git_metadata(&metadata, budget)?;
    budget.remaining("sync prepared root")?;
    fsync(root).map_err(|error| crate::syscall("sync Git workspace root", error))?;
    Ok(())
}

fn reject_filters(
    workspace: &ManagedWorkspace,
    budget: &Budget<'_>,
    commit: &str,
    policy: &GitMaterializationPolicy,
    paths: &[&[u8]],
) -> Result<(), GitWorkspaceError> {
    let mut batch = Vec::new();
    for path in paths {
        if path.len() >= MAX_PROCESS_STDIN_BYTES {
            return Err(GitWorkspaceError::InputTooLarge {
                size: path.len() + 1,
                maximum: MAX_PROCESS_STDIN_BYTES,
            });
        }
        if batch.len() + path.len() + 1 > MAX_PROCESS_STDIN_BYTES {
            check_filter_batch(
                workspace,
                budget,
                commit,
                policy,
                std::mem::take(&mut batch),
            )?;
        }
        batch.extend_from_slice(path);
        batch.push(0);
    }
    if !batch.is_empty() {
        check_filter_batch(workspace, budget, commit, policy, batch)?;
    }
    Ok(())
}

fn check_filter_batch(
    workspace: &ManagedWorkspace,
    budget: &Budget<'_>,
    commit: &str,
    policy: &GitMaterializationPolicy,
    batch: Vec<u8>,
) -> Result<(), GitWorkspaceError> {
    let command = [
        "check-attr".into(),
        "--all".into(),
        "-z".into(),
        "--stdin".into(),
    ];
    let output = run(
        workspace,
        &[],
        budget,
        "check attributes",
        isolated_args(commit, policy, &command),
        ProcessStdin::Bytes(batch),
        ProcessFilesystemScope::WorkspaceReadOnly,
        ATTRIBUTE_OUTPUT_LIMIT,
    )?;
    let bytes = success(output, "check attributes")?;
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err(GitWorkspaceError::InvalidGitOutput {
            stage: "check attributes",
        });
    }
    let mut fields = bytes.split(|byte| *byte == 0);
    while let Some(path) = fields.next() {
        if path.is_empty() && fields.clone().next().is_none() {
            break;
        }
        let attribute = fields.next().ok_or(GitWorkspaceError::InvalidGitOutput {
            stage: "check attributes",
        })?;
        let value = fields.next().ok_or(GitWorkspaceError::InvalidGitOutput {
            stage: "check attributes",
        })?;
        if attribute == b"filter" {
            if value == b"unset" || value == b"set" || value == b"unspecified" {
                check_filter_state(workspace, budget, commit, policy, path)?;
            } else {
                return Err(GitWorkspaceError::ExternalFilter {
                    path: path.to_vec(),
                    value: value.to_vec(),
                });
            }
        }
    }
    Ok(())
}

fn check_filter_state(
    workspace: &ManagedWorkspace,
    budget: &Budget<'_>,
    commit: &str,
    policy: &GitMaterializationPolicy,
    path: &[u8],
) -> Result<(), GitWorkspaceError> {
    let path =
        std::str::from_utf8(path).map_err(|_| GitWorkspaceError::UnsupportedAttributePath {
            path: path.to_vec(),
        })?;
    // The ambiguous state must come from an H attribute file on this path's
    // ancestry. Use such a blob as cat-file input even when the queried path
    // is a new file and does not itself exist in H.
    let mut tree = vec![
        "--literal-pathspecs".into(),
        "ls-tree".into(),
        "-r".into(),
        "-z".into(),
        "--full-tree".into(),
        commit.into(),
        "--".into(),
        ".gitattributes".into(),
    ];
    for (index, _) in path.match_indices('/') {
        tree.push(format!("{}/.gitattributes", &path[..index]));
    }
    let tree = success(
        run(
            workspace,
            &[],
            budget,
            "find filter attribute blob",
            isolated_args(commit, policy, &tree),
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            SMALL_OUTPUT_LIMIT,
        )?,
        "find filter attribute blob",
    )?;
    let blob = tree
        .split(|byte| *byte == 0)
        .find_map(|entry| {
            let tab = entry.iter().position(|byte| *byte == b'\t')?;
            let mut header = entry[..tab].split(|byte| *byte == b' ');
            let mode = header.next()?;
            if mode != b"100644" && mode != b"100755" {
                return None;
            }
            if header.next()? != b"blob" {
                return None;
            }
            std::str::from_utf8(header.next()?).ok()
        })
        .ok_or(GitWorkspaceError::InvalidGitOutput {
            stage: "find filter attribute blob",
        })?;
    if blob.len() != commit.len() || !is_full_oid(blob) {
        return Err(GitWorkspaceError::InvalidGitOutput {
            stage: "find filter attribute blob",
        });
    }
    let mut argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        PROBE_FILTER_GIT.into(),
        "codepursuit-git".into(),
        object_format(commit).into(),
    ];
    argv.extend(git_args().into_iter().skip(1));
    for name in ["set", "unset", "unspecified"] {
        argv.extend(["-c".into(), format!("filter.{name}.required=true")]);
    }
    argv.extend([
        format!("--attr-source={commit}"),
        "cat-file".into(),
        "--filters".into(),
        format!("--path={path}"),
        blob.into(),
    ]);
    success(
        run(
            workspace,
            &[],
            budget,
            "check filter state",
            argv,
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            SMALL_OUTPUT_LIMIT,
        )?,
        "check filter state",
    )?;
    Ok(())
}

/// Prepare an already-owned empty root from a complete commit OID.
///
/// Only the staging root and source reference are mounted, with the latter
/// read-only. The entire operation shares one timeout and cancellation token.
/// A failure leaves all staging contents for the caller to handle.
/// Only objects reachable from the supplied commit are imported. A linked
/// source whose Git metadata lies outside the reference mount fails.
/// Configured promisor sources are rejected; missing historical objects fail.
/// Success includes syncing the checkout, Git metadata, and staging root.
/// Publication separately syncs the directory containing the renamed root.
/// After publication renames the root, reopen it and check this binding before
/// using it for normalization.
/// Git tree and per-batch attribute output are each limited to 32 MiB.
/// A filter driver is rejected before checkout. Ambiguous check-attr values
/// are resolved with a temporary Git configuration that has no filter commands.
pub fn prepare_git_workspace(
    staging: &ManagedWorkspace,
    source: &ReferenceDirectory,
    commit: &str,
    policy: &GitMaterializationPolicy,
    timeout: Duration,
    cancellation: &ProcessCancellation,
) -> Result<PreparedGitWorkspace, GitWorkspaceError> {
    let budget = Budget {
        started: Instant::now(),
        timeout,
        cancellation,
    };
    budget.remaining("validate input")?;
    if !is_full_oid(commit) {
        return Err(GitWorkspaceError::InvalidCommitOid);
    }
    if !staging.list_bounded(None, 1)?.entries().is_empty() {
        return Err(GitWorkspaceError::NonEmptyStagingRoot);
    }
    let resolved = validate_source(staging, source, &budget, commit)?;
    let mut init = git_args();
    init.extend([
        "init".into(),
        "--quiet".into(),
        "--template=/tmp/codepursuit-home".into(),
        format!("--object-format={}", object_format(&resolved)),
        "/workspace".into(),
    ]);
    success(
        run(
            staging,
            &[],
            &budget,
            "initialize staging repository",
            init,
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadWrite,
            SMALL_OUTPUT_LIMIT,
        )?,
        "initialize staging repository",
    )?;
    let pack = vec![
        "/bin/sh".into(),
        "-c".into(),
        PACK_GIT.into(),
        "codepursuit-git".into(),
        format!("/references/{}", source.id()),
    ];
    success(
        run(
            staging,
            std::slice::from_ref(source),
            &budget,
            "import commit objects",
            pack,
            ProcessStdin::Bytes(format!("{resolved}\n").into_bytes()),
            ProcessFilesystemScope::WorkspaceReadWrite,
            SMALL_OUTPUT_LIMIT,
        )?,
        "import commit objects",
    )?;

    let mut tree = git_args();
    tree.extend([
        "ls-tree".into(),
        "-r".into(),
        "-z".into(),
        "--full-tree".into(),
        resolved.clone(),
    ]);
    let tree = success(
        run(
            staging,
            &[],
            &budget,
            "list commit tree",
            tree,
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadOnly,
            TREE_OUTPUT_LIMIT,
        )?,
        "list commit tree",
    )?;
    if !tree.is_empty() && tree.last() != Some(&0) {
        return Err(GitWorkspaceError::InvalidGitOutput {
            stage: "list commit tree",
        });
    }
    let mut entries = Vec::new();
    for entry in tree
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let tab = entry.iter().position(|byte| *byte == b'\t').ok_or(
            GitWorkspaceError::InvalidGitOutput {
                stage: "list commit tree",
            },
        )?;
        let header = &entry[..tab];
        let mode = header.split(|byte| *byte == b' ').next().ok_or(
            GitWorkspaceError::InvalidGitOutput {
                stage: "list commit tree",
            },
        )?;
        let path = &entry[tab + 1..];
        if mode != b"100644" && mode != b"100755" && mode != b"120000" {
            return Err(GitWorkspaceError::UnsupportedTreeEntry {
                path: path.to_vec(),
                mode: mode.to_vec(),
            });
        }
        entries.push(CheckoutEntry {
            path,
            symlink: mode == b"120000",
        });
    }
    let paths: Vec<_> = entries.iter().map(|entry| entry.path).collect();
    reject_filters(staging, &budget, &resolved, policy, &paths)?;
    for (key, value) in [
        ("core.autocrlf", policy.autocrlf.as_str()),
        ("core.eol", policy.eol.as_str()),
        ("core.safecrlf", policy.safecrlf.as_str()),
        (
            "core.checkRoundtripEncoding",
            policy.check_roundtrip_encoding.as_str(),
        ),
        ("core.symlinks", "true"),
    ] {
        let mut configure = git_args();
        configure.extend(["config".into(), "--local".into(), key.into(), value.into()]);
        success(
            run(
                staging,
                &[],
                &budget,
                "configure staging repository",
                configure,
                ProcessStdin::Null,
                ProcessFilesystemScope::WorkspaceReadWrite,
                SMALL_OUTPUT_LIMIT,
            )?,
            "configure staging repository",
        )?;
    }
    let mut checkout = git_args();
    checkout.extend(policy_args(policy));
    checkout.extend([
        format!("--attr-source={resolved}"),
        "checkout".into(),
        "--quiet".into(),
        "--detach".into(),
        resolved.clone(),
    ]);
    success(
        run(
            staging,
            &[],
            &budget,
            "checkout",
            checkout,
            ProcessStdin::Null,
            ProcessFilesystemScope::WorkspaceReadWrite,
            SMALL_OUTPUT_LIMIT,
        )?,
        "checkout",
    )?;
    sync_prepared_root(&staging.root, &entries, &budget)?;
    staging.revalidate_root()?;
    budget.remaining("complete preparation")?;
    Ok(PreparedGitWorkspace {
        root_binding: staging.binding().clone(),
        commit: resolved,
        policy: policy.clone(),
    })
}

/// Interpret P0 with the saved commit and policy without reading the child's
/// later configuration or attributes. The returned value is the complete blob
/// OID. Git writes objects and the index only in its temporary directory;
/// the parent and child indexes and object stores are not written. Input
/// admission is limited to 64 MiB, while the temporary objects, index and input
/// share the Strong executor's 64 MiB scratch filesystem.
pub fn normalize_git_blob(
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
    path: &WorkspaceRelativePathV1,
    bytes: &[u8],
    timeout: Duration,
    cancellation: &ProcessCancellation,
) -> Result<String, GitWorkspaceError> {
    let budget = Budget {
        started: Instant::now(),
        timeout,
        cancellation,
    };
    budget.remaining("validate input")?;
    workspace.revalidate_root()?;
    if workspace.binding() != &prepared.root_binding {
        return Err(GitWorkspaceError::RootBindingMismatch);
    }
    crate::validate_policy_path(path)?;
    if !is_full_oid(&prepared.commit) {
        return Err(GitWorkspaceError::InvalidCommitOid);
    }
    if bytes.len() as u64 > MAX_MANAGED_BLOB_BYTES {
        return Err(GitWorkspaceError::InputTooLarge {
            size: bytes.len(),
            maximum: MAX_MANAGED_BLOB_BYTES as usize,
        });
    }
    reject_alternates(workspace)?;
    reject_filters(
        workspace,
        &budget,
        &prepared.commit,
        &prepared.policy,
        &[path.as_str().as_bytes()],
    )?;
    let parent = path
        .as_str()
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent);
    let mut argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        NORMALIZE_GIT.into(),
        "codepursuit-git".into(),
        object_format(&prepared.commit).into(),
        bytes.len().to_string(),
        path.as_str().into(),
        parent.into(),
        prepared.commit.clone(),
    ];
    argv.extend(git_args().into_iter().skip(1));
    argv.extend(policy_args(&prepared.policy));
    argv.extend([
        format!("--attr-source={}", prepared.commit),
        "--literal-pathspecs".into(),
    ]);
    let intent = intent(
        argv,
        ProcessStdin::Null,
        ProcessFilesystemScope::WorkspaceReadOnly,
        SMALL_OUTPUT_LIMIT,
        budget.remaining("normalize")?,
    );
    let roots = [workspace];
    let sources = ProcessExecutionSources::new(&roots, &[], workspace.binding().workspace_id());
    let mut session = workspace
        .start_process_session_with_sources(
            &intent,
            ProcessSandboxLevel::Strong,
            cancellation,
            &sources,
        )
        .map_err(|error| process_error("normalize", error))?;
    let result = (|| {
        let ready = session
            .read_line(
                SESSION_LINE_LIMIT,
                budget.remaining("normalize startup")?,
                cancellation,
            )
            .map_err(|error| process_error("normalize startup", error))?;
        if ready != b"READY\n" {
            return Err(
                normalize_failure(&ready).unwrap_or(GitWorkspaceError::InvalidGitOutput {
                    stage: "normalize startup",
                }),
            );
        }
        for chunk in bytes.chunks(MAX_PROCESS_STDIN_BYTES) {
            if let Err(error) =
                session.write(chunk, budget.remaining("normalize input")?, cancellation)
            {
                let input_closed = match &error {
                    ProcessExecutionError::SessionTerminated(ProcessTermination::Exited {
                        ..
                    })
                    | ProcessExecutionError::SessionEof
                    | ProcessExecutionError::SessionClosed => true,
                    ProcessExecutionError::Io { source, .. } => {
                        source.kind() == io::ErrorKind::BrokenPipe
                    }
                    _ => false,
                };
                if input_closed && let Ok(remaining) = budget.remaining("normalize input result") {
                    match session.read_line(SESSION_LINE_LIMIT, remaining, cancellation) {
                        Ok(line) => {
                            if let Some(failure) = normalize_failure(&line) {
                                return Err(failure);
                            }
                        }
                        Err(ProcessExecutionError::SessionTerminated(
                            ProcessTermination::Cancelled,
                        )) => {
                            return Err(GitWorkspaceError::Cancelled {
                                stage: "normalize input result",
                            });
                        }
                        Err(_) => {}
                    }
                }
                return Err(process_error("normalize input", error));
            }
        }
        let line = session
            .read_line(
                SESSION_LINE_LIMIT,
                budget.remaining("normalize result")?,
                cancellation,
            )
            .map_err(|error| process_error("normalize result", error))?;
        if let Some(oid) = line.strip_prefix(b"OK ") {
            return parse_oid(oid, prepared.commit.len(), "normalize result");
        }
        if let Some(failure) = normalize_failure(&line) {
            return Err(failure);
        }
        Err(GitWorkspaceError::InvalidGitOutput {
            stage: "normalize result",
        })
    })();
    match session.close() {
        Ok(()) => {
            let oid = result?;
            budget.remaining("complete normalization")?;
            Ok(oid)
        }
        Err(source) => Err(GitWorkspaceError::Cleanup {
            operation: result.err().map(Box::new),
            source,
        }),
    }
}

fn normalize_failure(line: &[u8]) -> Option<GitWorkspaceError> {
    for (prefix, stage) in [
        (b"FIFO_ERROR ".as_slice(), "create normalize FIFOs"),
        (
            b"COLLECTOR_ERROR ".as_slice(),
            "collect normalize diagnostics",
        ),
        (b"INIT_ERROR ".as_slice(), "initialize normalize repository"),
        (b"DIRECTORY_ERROR ".as_slice(), "create P0 directory"),
        (
            b"READ_TREE_ERROR ".as_slice(),
            "read H into temporary index",
        ),
        (b"INPUT_ERROR ".as_slice(), "write P0 input"),
        (b"INPUT_STAT_ERROR ".as_slice(), "stat P0 input"),
        (b"UPDATE_INDEX_ERROR ".as_slice(), "update temporary index"),
        (b"LIST_INDEX_ERROR ".as_slice(), "read temporary index"),
    ] {
        if line.starts_with(prefix) {
            return Some(parse_session_error(stage, prefix, line));
        }
    }
    let short = line.strip_prefix(b"SHORT_INPUT ")?;
    let Some(short) = short.strip_suffix(b"\n") else {
        return Some(GitWorkspaceError::InvalidGitOutput {
            stage: "write P0 input",
        });
    };
    let mut lengths = short.split(|byte| *byte == b' ');
    let expected = lengths
        .next()
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<u64>().ok());
    let actual = lengths
        .next()
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<u64>().ok());
    if let (Some(expected), Some(actual), None) = (expected, actual, lengths.next()) {
        return Some(GitWorkspaceError::Process {
            stage: "write P0 input",
            source: ProcessExecutionError::Io {
                operation: "materialize P0 input",
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("P0 input ended after {actual} bytes; expected {expected}"),
                ),
            },
        });
    }
    Some(GitWorkspaceError::InvalidGitOutput {
        stage: "write P0 input",
    })
}

fn parse_session_error(stage: &'static str, prefix: &[u8], line: &[u8]) -> GitWorkspaceError {
    let Some(detail) = line
        .strip_prefix(prefix)
        .and_then(|line| line.strip_suffix(b"\n"))
    else {
        return GitWorkspaceError::InvalidGitOutput { stage };
    };
    let mut parts = detail.splitn(3, |byte| *byte == b' ');
    let code = parts
        .next()
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<i32>().ok());
    let size = parts
        .next()
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<usize>().ok());
    let stderr = parts.next().and_then(decode_diagnostic);
    match (code, size, stderr) {
        (Some(code), Some(size), Some(stderr)) if stderr.len() <= size => {
            let omitted_bytes = size - stderr.len();
            GitWorkspaceError::Git {
                stage,
                code: Some(code),
                stderr,
                omitted_bytes,
            }
        }
        _ => GitWorkspaceError::InvalidGitOutput { stage },
    }
}

fn decode_diagnostic(hex: &[u8]) -> Option<Vec<u8>> {
    if hex.len() > 8192 || !hex.len().is_multiple_of(2) {
        return None;
    }
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    hex.chunks_exact(2)
        .map(|pair| Some((nibble(pair[0])? << 4) | nibble(pair[1])?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct SyncFixture(PathBuf);

    impl SyncFixture {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let path = std::env::temp_dir().join(format!(
                "codepursuit-git-sync-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            let fixture = Self(path);
            fs::create_dir(fixture.0.join(".git")).unwrap();
            fs::create_dir(fixture.0.join("nested")).unwrap();
            fixture
        }
    }

    impl Drop for SyncFixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn sync_prepared_root_accepts_large_sparse_checkout_file() {
        let fixture = SyncFixture::new("large");
        let file = File::create(fixture.0.join("nested/large.bin")).unwrap();
        file.set_len(MAX_MANAGED_BLOB_BYTES + 1).unwrap();
        fs::create_dir_all(fixture.0.join(".git/objects/pack")).unwrap();
        fs::write(fixture.0.join(".git/objects/pack/example.pack"), b"pack").unwrap();
        fs::write(fixture.0.join(".git/HEAD"), b"head").unwrap();
        let root = File::open(&fixture.0).unwrap();
        let cancellation = ProcessCancellation::default();
        let budget = Budget {
            started: Instant::now(),
            timeout: Duration::from_secs(30),
            cancellation: &cancellation,
        };
        let entries = [CheckoutEntry {
            path: b"nested/large.bin",
            symlink: false,
        }];

        sync_prepared_root(&root, &entries, &budget).unwrap();
        assert_eq!(file.metadata().unwrap().len(), MAX_MANAGED_BLOB_BYTES + 1);
    }

    #[test]
    fn sync_prepared_root_reports_git_metadata_open_failure() {
        let fixture = SyncFixture::new("metadata-permission");
        let config = fixture.0.join(".git/config");
        fs::write(&config, b"config").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o0)).unwrap();
        if File::open(&config).is_ok() {
            eprintln!("SKIP: this process can read files without permission bits");
            return;
        }
        fs::write(fixture.0.join("nested/file"), b"checkout").unwrap();
        let root = File::open(&fixture.0).unwrap();
        let cancellation = ProcessCancellation::default();
        let budget = Budget {
            started: Instant::now(),
            timeout: Duration::from_secs(30),
            cancellation: &cancellation,
        };
        let entries = [CheckoutEntry {
            path: b"nested/file",
            symlink: false,
        }];

        let error = sync_prepared_root(&root, &entries, &budget).unwrap_err();
        assert!(matches!(
            error,
            GitWorkspaceError::Workspace(WorkspaceFsError::Io {
                operation: "open Git metadata file",
                errno,
            }) if errno == Errno::ACCESS.raw_os_error()
        ));
    }

    #[test]
    fn sync_stage_observes_existing_cancellation_and_deadline() {
        let fixture = SyncFixture::new("budget");
        fs::write(fixture.0.join("nested/file"), b"checkout").unwrap();
        fs::write(fixture.0.join(".git/HEAD"), b"head").unwrap();
        let root = File::open(&fixture.0).unwrap();
        let cancellation = ProcessCancellation::default();
        let budget = Budget {
            started: Instant::now(),
            timeout: Duration::from_secs(30),
            cancellation: &cancellation,
        };
        let entries = [CheckoutEntry {
            path: b"nested/file",
            symlink: false,
        }];
        sync_checkout_entries(&root, &entries, &budget).unwrap();
        let metadata = open_sync_entry(&root, b".git", true, "open Git metadata root").unwrap();
        cancellation.cancel();
        assert!(matches!(
            sync_git_metadata(&metadata, &budget),
            Err(GitWorkspaceError::Cancelled {
                stage: "sync Git metadata"
            })
        ));
        assert!(matches!(
            sync_prepared_root(&root, &entries, &budget),
            Err(GitWorkspaceError::Cancelled {
                stage: "sync checkout"
            })
        ));

        let not_cancelled = ProcessCancellation::default();
        let expired = Budget {
            started: budget.started,
            timeout: Duration::ZERO,
            cancellation: &not_cancelled,
        };
        assert!(matches!(
            sync_prepared_root(&root, &entries, &expired),
            Err(GitWorkspaceError::TimedOut {
                stage: "sync checkout"
            })
        ));
    }
}
