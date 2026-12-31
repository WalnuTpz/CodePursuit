mod git_worktree;
use super::{
    ManagedWorkspace, ReferenceDirectory, ReferenceDirectoryError, WorkspaceFsError,
    reject_workspace_overlaps,
};
use crate::SocketCancellation;
use codepursuit_core::{IntentDigest, WorkspaceRelativePathV1};
use codepursuit_protocol::WorkspaceId;
use git_worktree::GitWorktree;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open};
use rustix::io::{Errno, FdFlags, dup, fcntl_dupfd_cloexec, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open, pidfd_send_signal};
use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SUPERVISION_INTERVAL: Duration = Duration::from_millis(10);
const BACKGROUND_READINESS_TIMEOUT: Duration = Duration::from_secs(120);
const BUBBLEWRAP: &str = "/usr/bin/bwrap";
const PRLIMIT: &str = "/usr/bin/prlimit";
const SANDBOX_WORKSPACE: &str = "/workspace";
const SANDBOX_REFERENCES: &str = "/references";
const SANDBOX_STATUS_LIMIT: usize = 8 * 1024;
const STRONG_READY: &[u8] = b"CODEPURSUIT_STRONG_READY_V1\n";
const STRONG_TERMINAL_READY: &[u8] = b"CODEPURSUIT_STRONG_TERMINAL_READY_V1";
const STRONG_NOFILE_LIMIT: u64 = 256;
const STRONG_TMPFS_BYTES: u64 = 64 * 1024 * 1024;
const STRONG_EXTENDED_TMPFS_BYTES: u64 = 512 * 1024 * 1024;
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const RUST_GUEST_ROOT: &str = "/toolchains/rust";
const NODE_GUEST_ROOT: &str = "/toolchains/node";
const CARGO_HOME: &str = "/tmp/codepursuit-cargo-home";
const CARGO_REGISTRY_GUEST_ROOT: &str = "/tmp/codepursuit-cargo-home/registry";
const PROCESS_HOME: &str = "/tmp/codepursuit-home";
const SESSION_CLOSE_GRACE: Duration = Duration::from_millis(250);
const SESSION_IO_CHUNK_BYTES: usize = 8192;
const FOREGROUND_DRAIN_GRACE: Duration = Duration::from_millis(250);
const FOREGROUND_FINAL_DRAIN_BYTES: usize = SESSION_IO_CHUNK_BYTES * 8;
pub const MAX_PROCESS_STDIN_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSandboxLevel {
    Strong,
    /// The adapter supervises argv, environment, cwd, output, and the process group, but does not
    /// enforce the requested network or filesystem scope in the kernel.
    Guarded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessNetworkPolicy {
    Denied,
    Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessFilesystemScope {
    None,
    WorkspaceReadOnly,
    WorkspaceReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessStdin {
    Null,
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIntent {
    pub intent_digest: IntentDigest,
    pub argv: Vec<String>,
    pub cwd: Option<WorkspaceRelativePathV1>,
    pub environment: BTreeMap<String, String>,
    pub stdin: ProcessStdin,
    pub capture_limit_bytes: usize,
    pub timeout: Duration,
    pub requested_network: ProcessNetworkPolicy,
    pub requested_filesystem: ProcessFilesystemScope,
}

/// The writable roots, read-only references, and working root selected for one process call.
/// Strong execution mounts only these roots. Guarded execution still has host filesystem access;
/// this selection controls its initial cwd and does not claim kernel confinement.
#[derive(Debug)]
pub struct ProcessExecutionSources<'a> {
    writable_roots: &'a [&'a ManagedWorkspace],
    references: &'a [ReferenceDirectory],
    cwd_workspace_id: WorkspaceId,
    git_worktree: Option<GitWorktree>,
}

impl<'a> ProcessExecutionSources<'a> {
    pub fn new(
        writable_roots: &'a [&'a ManagedWorkspace],
        references: &'a [ReferenceDirectory],
        cwd_workspace_id: &WorkspaceId,
    ) -> Self {
        Self {
            writable_roots,
            references,
            cwd_workspace_id: cwd_workspace_id.clone(),
            git_worktree: None,
        }
    }

    /// Restrict an internal Git query to a single worktree and, when registered,
    /// the read-only Git directory of an independently authorized main checkout.
    pub fn for_git(
        selected: &'a [&'a ManagedWorkspace; 1],
        other: Option<&ManagedWorkspace>,
    ) -> Result<Self, ProcessExecutionError> {
        let mut sources = Self::new(selected, &[], selected[0].binding().workspace_id());
        if let Some(owner) = other {
            sources.git_worktree = GitWorktree::discover(selected[0], owner)?;
        }
        Ok(sources)
    }

    pub fn git_registration(&self) -> Option<(&WorkspaceId, &str)> {
        self.git_worktree
            .as_ref()
            .map(|git| (&git.owner, git.name.as_str()))
    }

    pub fn writable_roots(&self) -> &[&'a ManagedWorkspace] {
        self.writable_roots
    }

    pub fn references(&self) -> &[ReferenceDirectory] {
        self.references
    }

    pub fn cwd_workspace_id(&self) -> &WorkspaceId {
        &self.cwd_workspace_id
    }
}

#[derive(Debug)]
pub struct ProcessToolchains {
    rust: Option<ProcessToolchainDirectory>,
    node: Option<ProcessToolchainDirectory>,
    cargo_registry: Option<ProcessToolchainDirectory>,
}

#[derive(Debug)]
struct ProcessToolchainDirectory {
    declared_path: PathBuf,
    directory: File,
}

#[derive(Debug)]
struct ToolchainMount {
    fd: OwnedFd,
    guest_path: &'static str,
}

struct ReferenceMount {
    fd: OwnedFd,
    id: String,
}

struct WorkspaceMount {
    sibling_alias: Option<PathBuf>,
    fd: OwnedFd,
    guest_path: String,
}

struct StrongProcessPreparation {
    command: Command,
    inherited_fds: Vec<OwnedFd>,
    status_channel: (UnixStream, UnixStream),
    terminal_master: Option<File>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewRole {
    Application,
    StdioMcp,
}

/// A private, fixed-target bridge capability. The only exposed constructors select one of the
/// product's two roles; callers cannot choose a proxy destination or guest mount path.
#[derive(Debug, Clone)]
pub struct ProcessPreviewCapability {
    role: PreviewRole,
    port: std::num::NonZeroU16,
    runtime_directory: Arc<File>,
    artifact_directory: Option<Arc<File>>,
    runtime_host_path: PathBuf,
}

impl ProcessPreviewCapability {
    pub fn port(&self) -> u16 {
        self.port.get()
    }

    pub fn background_application(
        port: u16,
        runtime_directory: File,
        runtime_host_path: PathBuf,
    ) -> Result<Self, ProcessExecutionError> {
        Self::new(
            PreviewRole::Application,
            port,
            runtime_directory,
            None,
            runtime_host_path,
        )
    }

    pub fn stdio_mcp(
        port: u16,
        runtime_directory: File,
        artifact_directory: File,
        runtime_host_path: PathBuf,
    ) -> Result<Self, ProcessExecutionError> {
        Self::new(
            PreviewRole::StdioMcp,
            port,
            runtime_directory,
            Some(artifact_directory),
            runtime_host_path,
        )
    }

    fn new(
        role: PreviewRole,
        port: u16,
        runtime_directory: File,
        artifact_directory: Option<File>,
        runtime_host_path: PathBuf,
    ) -> Result<Self, ProcessExecutionError> {
        let port = std::num::NonZeroU16::new(port)
            .ok_or(ProcessExecutionError::InvalidPreviewCapability)?;
        if !runtime_host_path.is_absolute()
            || rustix::fs::FileType::from_raw_mode(
                rustix::fs::fstat(&runtime_directory)
                    .map_err(|error| ProcessExecutionError::Io {
                        operation: "stat preview channel directory",
                        source: io::Error::from_raw_os_error(error.raw_os_error()),
                    })?
                    .st_mode,
            ) != rustix::fs::FileType::Directory
        {
            return Err(ProcessExecutionError::InvalidPreviewCapability);
        }
        if let Some(artifact_directory) = &artifact_directory
            && rustix::fs::FileType::from_raw_mode(
                rustix::fs::fstat(artifact_directory)
                    .map_err(|error| ProcessExecutionError::Io {
                        operation: "stat preview artifact directory",
                        source: io::Error::from_raw_os_error(error.raw_os_error()),
                    })?
                    .st_mode,
            ) != rustix::fs::FileType::Directory
        {
            return Err(ProcessExecutionError::InvalidPreviewCapability);
        }
        if (role == PreviewRole::StdioMcp) != artifact_directory.is_some() {
            return Err(ProcessExecutionError::InvalidPreviewCapability);
        }
        Ok(Self {
            role,
            port,
            runtime_directory: Arc::new(runtime_directory),
            artifact_directory: artifact_directory.map(Arc::new),
            runtime_host_path,
        })
    }
}

struct StrongPreviewMounts {
    runtime_directory: OwnedFd,
    artifact_directory: Option<OwnedFd>,
    helper_binary: OwnedFd,
}

impl ProcessToolchains {
    pub fn open(
        rust: Option<&Path>,
        node: Option<&Path>,
        cargo_registry: Option<&Path>,
    ) -> Result<Self, ProcessExecutionError> {
        Ok(Self {
            rust: open_toolchain_directory(rust, "Rust toolchain root", "rust")?,
            node: open_toolchain_directory(node, "Node toolchain root", "node")?,
            cargo_registry: open_toolchain_directory(
                cargo_registry,
                "Cargo registry cache",
                "cargo_registry",
            )?,
        })
    }

    pub(crate) fn try_clone(&self) -> Result<Self, ProcessExecutionError> {
        Ok(Self {
            rust: self
                .rust
                .as_ref()
                .map(ProcessToolchainDirectory::try_clone)
                .transpose()?,
            node: self
                .node
                .as_ref()
                .map(ProcessToolchainDirectory::try_clone)
                .transpose()?,
            cargo_registry: self
                .cargo_registry
                .as_ref()
                .map(ProcessToolchainDirectory::try_clone)
                .transpose()?,
        })
    }

    pub(crate) fn environment(&self) -> BTreeMap<String, String> {
        let mut path = Vec::with_capacity(3);
        if self.rust.is_some() {
            path.push(format!("{RUST_GUEST_ROOT}/bin"));
        }
        if self.node.is_some() {
            path.push(format!("{NODE_GUEST_ROOT}/bin"));
        }
        path.push(SYSTEM_PATH.to_owned());

        let mut environment = default_process_environment();
        environment.insert("PATH".to_owned(), path.join(":"));
        if self.rust.is_some() {
            environment.insert(
                "LD_LIBRARY_PATH".to_owned(),
                format!("{RUST_GUEST_ROOT}/lib"),
            );
        }
        if self.rust.is_some() || self.node.is_some() || self.cargo_registry.is_some() {
            environment.insert("CARGO_HOME".to_owned(), CARGO_HOME.to_owned());
            environment.insert("CARGO_NET_OFFLINE".to_owned(), "true".to_owned());
        }
        environment
    }

    pub(crate) fn resources(&self, sandbox_level: ProcessSandboxLevel) -> Vec<String> {
        let mut resources = Vec::with_capacity(3);
        if sandbox_level == ProcessSandboxLevel::Guarded {
            if let Some(directory) = &self.rust {
                resources.push(format!(
                    "toolchain:rust:{}:host-path",
                    directory.declared_path.display()
                ));
            }
            if let Some(directory) = &self.node {
                resources.push(format!(
                    "toolchain:node:{}:host-path",
                    directory.declared_path.display()
                ));
            }
            return resources;
        }
        if let Some(directory) = &self.rust {
            resources.push(format!(
                "toolchain:rust:{}:read-only:{RUST_GUEST_ROOT}",
                directory.declared_path.display()
            ));
        }
        if let Some(directory) = &self.node {
            resources.push(format!(
                "toolchain:node:{}:read-only:{NODE_GUEST_ROOT}",
                directory.declared_path.display()
            ));
        }
        if let Some(directory) = &self.cargo_registry {
            resources.push(format!(
                "toolchain:cargo-registry:{}:read-only:{CARGO_REGISTRY_GUEST_ROOT}",
                directory.declared_path.display()
            ));
        }
        resources
    }

    pub(crate) fn reject_workspace_overlap(
        &self,
        workspace_root: &File,
    ) -> Result<(), ProcessExecutionError> {
        let workspace_path = proc_fd_path(
            workspace_root,
            "resolve Workspace root for process toolchains",
        )?;
        for (name, directory) in [
            ("rust", self.rust.as_ref()),
            ("node", self.node.as_ref()),
            ("cargo_registry", self.cargo_registry.as_ref()),
        ] {
            let Some(directory) = directory else {
                continue;
            };
            let toolchain_path = proc_fd_path(
                &directory.directory,
                "resolve configured process toolchain directory",
            )?;
            if paths_overlap(&workspace_path, &toolchain_path) {
                return Err(ProcessExecutionError::ToolchainWorkspaceOverlap {
                    name,
                    toolchain_path,
                    workspace_path,
                });
            }
        }
        Ok(())
    }

    fn duplicate_mounts(&self) -> Result<Vec<ToolchainMount>, ProcessExecutionError> {
        let mut mounts = Vec::with_capacity(3);
        for (directory, guest_path) in [
            (self.rust.as_ref(), RUST_GUEST_ROOT),
            (self.node.as_ref(), NODE_GUEST_ROOT),
            (self.cargo_registry.as_ref(), CARGO_REGISTRY_GUEST_ROOT),
        ] {
            if let Some(directory) = directory {
                mounts.push(ToolchainMount {
                    fd: dup(&directory.directory).map_err(|error| ProcessExecutionError::Io {
                        operation: "duplicate configured process toolchain directory",
                        source: io::Error::from_raw_os_error(error.raw_os_error()),
                    })?,
                    guest_path,
                });
            }
        }
        Ok(mounts)
    }
}

impl ProcessToolchainDirectory {
    fn try_clone(&self) -> Result<Self, ProcessExecutionError> {
        Ok(Self {
            declared_path: self.declared_path.clone(),
            directory: self
                .directory
                .try_clone()
                .map_err(|source| ProcessExecutionError::Io {
                    operation: "duplicate configured process toolchain directory",
                    source,
                })?,
        })
    }
}

fn proc_fd_path(file: &File, operation: &'static str) -> Result<PathBuf, ProcessExecutionError> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|source| ProcessExecutionError::Io { operation, source })
}

fn duplicate_reference_mounts(
    references: &[ReferenceDirectory],
) -> Result<Vec<ReferenceMount>, ProcessExecutionError> {
    references
        .iter()
        .map(|reference| {
            Ok(ReferenceMount {
                fd: dup(reference.root_file()).map_err(|error| ProcessExecutionError::Io {
                    operation: "duplicate anchored reference directory for bubblewrap",
                    source: io::Error::from_raw_os_error(error.raw_os_error()),
                })?,
                id: reference.id().to_owned(),
            })
        })
        .collect()
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub(crate) fn default_process_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), SYSTEM_PATH.to_owned()),
        ("HOME".to_owned(), PROCESS_HOME.to_owned()),
    ])
}

fn open_toolchain_directory(
    path: Option<&Path>,
    operation_name: &'static str,
    name: &'static str,
) -> Result<Option<ProcessToolchainDirectory>, ProcessExecutionError> {
    let Some(path) = path else {
        return Ok(None);
    };
    if !path.is_absolute() {
        return Err(ProcessExecutionError::ToolchainPathNotAbsolute {
            name,
            path: path.to_path_buf(),
        });
    }
    let directory = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| ProcessExecutionError::Io {
        operation: operation_name,
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })?
    .into();
    Ok(Some(ProcessToolchainDirectory {
        declared_path: path.to_path_buf(),
        directory,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSandboxPlan {
    intent_digest: IntentDigest,
    requested_level: ProcessSandboxLevel,
    requested_network: ProcessNetworkPolicy,
    requested_filesystem: ProcessFilesystemScope,
    max_open_files: Option<u64>,
}

impl ProcessSandboxPlan {
    pub fn intent_digest(&self) -> &IntentDigest {
        &self.intent_digest
    }

    pub fn requested_level(&self) -> ProcessSandboxLevel {
        self.requested_level
    }

    pub fn requested_network(&self) -> &ProcessNetworkPolicy {
        &self.requested_network
    }

    pub fn requested_filesystem(&self) -> ProcessFilesystemScope {
        self.requested_filesystem
    }

    pub fn workspace_mount_path(&self) -> Option<&'static str> {
        (self.requested_filesystem != ProcessFilesystemScope::None).then_some(SANDBOX_WORKSPACE)
    }

    pub fn max_open_files(&self) -> Option<u64> {
        self.max_open_files
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProcessCancellation {
    cancelled: Arc<AtomicBool>,
    socket: SocketCancellation,
}

impl ProcessCancellation {
    /// Use a one-way signal flag so checks before a write see cancellation
    /// immediately. Call `cancel` off the signal handler to wake blocked sockets.
    pub fn from_signal_flag(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            socket: SocketCancellation::default(),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.socket.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Returns the socket shutdown state shared with this owner cancellation token.
    pub fn socket_cancellation(&self) -> SocketCancellation {
        self.socket.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessTermination {
    Exited { code: Option<i32> },
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessOutputStream {
    Stdout,
    Stderr,
}

/// Why collection of one process output stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessCaptureEnd {
    Eof,
    DrainDeadline,
    ExecutionDeadline,
    Cancelled,
}

impl ProcessCaptureEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eof => "eof",
            Self::DrainDeadline => "drain_deadline",
            Self::ExecutionDeadline => "execution_deadline",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutputChunk {
    pub stream: ProcessOutputStream,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedProcessStream {
    bytes: Vec<u8>,
    head_len: usize,
    omitted_bytes: usize,
}

impl CapturedProcessStream {
    /// Returns a shorter head/tail view of the retained bytes.
    ///
    /// Bytes omitted by the original capture remain omitted in the preview. If the requested
    /// limit already covers all retained bytes, the existing head/tail boundary is preserved.
    pub fn preview(&self, limit: usize) -> Self {
        let retained_len = self.bytes.len();
        if limit >= retained_len {
            return self.clone();
        }

        let tail_len = limit / 2;
        let head_len = limit - tail_len;
        let mut bytes = Vec::with_capacity(limit);
        bytes.extend_from_slice(&self.bytes[..head_len]);
        bytes.extend_from_slice(&self.bytes[retained_len - tail_len..]);
        Self {
            bytes,
            head_len,
            omitted_bytes: self.omitted_bytes + retained_len - limit,
        }
    }

    /// Returns all retained bytes. When truncated, the retained head is immediately followed by
    /// the retained tail; use `head_bytes` and `tail_bytes` when stream positions matter.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn head_bytes(&self) -> &[u8] {
        &self.bytes[..self.head_len]
    }

    pub fn tail_bytes(&self) -> &[u8] {
        &self.bytes[self.head_len..]
    }

    pub fn omitted_bytes(&self) -> usize {
        self.omitted_bytes
    }

    pub fn was_truncated(&self) -> bool {
        self.omitted_bytes > 0
    }
}

type ProcessOutputCallback = Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturePrefixStatus {
    NotRequired,
    Complete,
    Incomplete,
    Mismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    sandbox_plan: ProcessSandboxPlan,
    termination: ProcessTermination,
    stdout: CapturedProcessStream,
    stderr: CapturedProcessStream,
    stdout_capture_end: ProcessCaptureEnd,
    stderr_capture_end: ProcessCaptureEnd,
    elapsed: Duration,
}

/// Called once with terminal output before a background process publishes completion.
pub type BackgroundProcessTerminalObserver = Box<dyn FnOnce(&ProcessOutput) + Send + 'static>;

/// A supervised non-interactive process which remains alive after the caller has
/// received Strong readiness. This is deliberately separate from
/// `ProcessSession`, which is reserved for framed MCP/LSP protocols.
pub struct BackgroundProcessHandle {
    inner: Arc<BackgroundProcessInner>,
    join: Mutex<BackgroundProcessJoin>,
    join_ready: Condvar,
}

struct BackgroundProcessJoin {
    worker: Option<thread::JoinHandle<Result<ProcessOutput, ProcessExecutionError>>>,
    result: Option<BackgroundJoinResult>,
}

enum BackgroundJoinResult {
    Success(ProcessOutput),
    Error(String),
}

enum BackgroundOutputReader {
    Pipes {
        stdout: std::process::ChildStdout,
        stderr: std::process::ChildStderr,
    },
    Terminal(File),
}

struct TerminalMasterReader {
    file: File,
    block_on_empty: bool,
}

trait ReadAsFd: Read + AsFd {}

impl<T: Read + AsFd> ReadAsFd for T {}

impl AsFd for TerminalMasterReader {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Read for TerminalMasterReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.file.read(buffer) {
                Err(error) if self.block_on_empty && error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(SUPERVISION_INTERVAL);
                }
                // Linux reports EIO on a PTY master after the last slave fd closes.
                Err(error) if error.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                    return Ok(0);
                }
                result => return result,
            }
        }
    }
}

struct BackgroundProcessInner {
    state: Mutex<BackgroundProcessState>,
    cancellation: ProcessCancellation,
    terminal_stdin: Option<Mutex<File>>,
}

struct BackgroundProcessState {
    sandbox_plan: ProcessSandboxPlan,
    stdout: HeadTailCapture,
    stderr: HeadTailCapture,
    termination: Option<ProcessTermination>,
    complete: bool,
    terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundProcessSnapshot {
    pub termination: Option<ProcessTermination>,
    pub stdout: CapturedProcessStream,
    pub stderr: CapturedProcessStream,
    pub complete: bool,
    pub terminal: bool,
}

impl BackgroundProcessHandle {
    pub fn snapshot(&self) -> BackgroundProcessSnapshot {
        let state = self
            .inner
            .state
            .lock()
            .expect("background process state lock poisoned");
        BackgroundProcessSnapshot {
            termination: state.termination,
            stdout: state.stdout.clone().finish(),
            stderr: state.stderr.clone().finish(),
            complete: state.complete,
            terminal: state.terminal,
        }
    }

    /// Write bounded bytes to this task's PTY. Successful return means the
    /// terminal accepted all bytes; it does not prove the child consumed them.
    /// On failure, inspect `bytes_written()` before deciding whether delivery
    /// may have occurred.
    pub fn write_stdin(
        &self,
        bytes: &[u8],
        timeout: Duration,
        external_cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessSessionWriteError> {
        let mut bytes_written = 0;
        let result = (|| {
            if bytes.len() > MAX_PROCESS_STDIN_BYTES {
                return Err(ProcessExecutionError::StdinTooLarge);
            }
            let terminal_stdin = self
                .inner
                .terminal_stdin
                .as_ref()
                .ok_or(ProcessExecutionError::BackgroundTerminalUnavailable)?;
            let mut terminal_stdin = terminal_stdin
                .lock()
                .expect("background process terminal stdin lock poisoned");
            let started = Instant::now();
            while bytes_written < bytes.len() {
                if self.inner.cancellation.is_cancelled() || external_cancellation.is_cancelled() {
                    return Err(ProcessExecutionError::TerminalWriteCancelled);
                }
                if self.is_complete() {
                    return Err(ProcessExecutionError::SessionClosed);
                }
                if started.elapsed() >= timeout {
                    return Err(ProcessExecutionError::TerminalWriteTimedOut);
                }
                match terminal_stdin.write(&bytes[bytes_written..]) {
                    Ok(0) => return Err(ProcessExecutionError::SessionEof),
                    Ok(amount) => bytes_written += amount,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if self.is_complete() {
                            return Err(ProcessExecutionError::SessionClosed);
                        }
                        session_io_pause(timeout.saturating_sub(started.elapsed()));
                    }
                    Err(source) if source.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                        return Err(ProcessExecutionError::SessionEof);
                    }
                    Err(source) => {
                        return Err(ProcessExecutionError::Io {
                            operation: "write background terminal stdin",
                            source,
                        });
                    }
                }
            }
            Ok(())
        })();
        result.map_err(|error| ProcessSessionWriteError {
            error,
            bytes_written,
        })
    }

    /// Set the size of this task's PTY. Success means the kernel accepted the
    /// dimensions; it does not prove the child has processed the change.
    pub fn resize_terminal(
        &self,
        rows: u16,
        cols: u16,
        external_cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessExecutionError> {
        if rows == 0 || cols == 0 {
            return Err(ProcessExecutionError::InvalidTerminalSize { rows, cols });
        }
        let terminal_stdin = self
            .inner
            .terminal_stdin
            .as_ref()
            .ok_or(ProcessExecutionError::BackgroundTerminalUnavailable)?;
        let terminal_stdin = terminal_stdin
            .lock()
            .expect("background process terminal stdin lock poisoned");
        if self.is_complete() {
            return Err(ProcessExecutionError::SessionClosed);
        }
        if self.inner.cancellation.is_cancelled() || external_cancellation.is_cancelled() {
            return Err(ProcessExecutionError::TerminalResizeCancelled);
        }

        // Completion is published after output capture finishes; the slave can
        // already have closed while the supervisor is still draining output.
        let mut descriptors = [PollFd::new(&*terminal_stdin, PollFlags::empty())];
        let no_wait = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        poll(&mut descriptors, Some(&no_wait)).map_err(|error| ProcessExecutionError::Io {
            operation: "check background terminal before resize",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })?;
        if descriptors[0].revents().contains(PollFlags::HUP) {
            return Err(ProcessExecutionError::SessionClosed);
        }

        tcsetwinsize(
            &*terminal_stdin,
            Winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .map_err(|error| ProcessExecutionError::Io {
            operation: "resize background terminal",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })
    }

    /// Request whole-group cancellation and wait for the monitor to reap the
    /// leader. A successful return is the confirmed cancellation boundary.
    pub fn stop(&self) -> Result<ProcessOutput, ProcessExecutionError> {
        self.inner.cancellation.cancel();
        self.join()
    }

    /// Wait for natural exit, deadline, or cancellation and return terminal
    /// output. Calling this after `stop` is idempotent.
    pub fn join(&self) -> Result<ProcessOutput, ProcessExecutionError> {
        let worker = {
            let mut join = self
                .join
                .lock()
                .expect("background process join lock poisoned");
            loop {
                if let Some(result) = join.result.as_ref() {
                    return match result {
                        BackgroundJoinResult::Success(output) => Ok(output.clone()),
                        BackgroundJoinResult::Error(detail) => {
                            Err(ProcessExecutionError::BackgroundStartupFailed {
                                detail: detail.clone(),
                            })
                        }
                    };
                }
                if let Some(worker) = join.worker.take() {
                    break worker;
                }
                join = self
                    .join_ready
                    .wait(join)
                    .expect("background process join lock poisoned");
            }
        };
        let result = worker
            .join()
            .map_err(|_| ProcessExecutionError::IoWorkerPanicked);
        let result = match result {
            Ok(result) => result,
            Err(error) => Err(error),
        };
        let stored = match &result {
            Ok(output) => BackgroundJoinResult::Success(output.clone()),
            Err(error) => BackgroundJoinResult::Error(error.to_string()),
        };
        let mut join = self
            .join
            .lock()
            .expect("background process join lock poisoned");
        join.result = Some(stored);
        self.join_ready.notify_all();
        result
    }

    pub fn is_complete(&self) -> bool {
        self.inner
            .state
            .lock()
            .expect("background process state lock poisoned")
            .complete
    }
}

impl ProcessOutput {
    pub fn effective_level(&self) -> ProcessSandboxLevel {
        self.sandbox_plan.requested_level()
    }

    pub fn sandbox_plan(&self) -> &ProcessSandboxPlan {
        &self.sandbox_plan
    }

    pub fn termination(&self) -> ProcessTermination {
        self.termination
    }

    /// Time from the start of supervision through output capture, in whole milliseconds.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.elapsed.as_millis()).expect("process duration fits in u64 milliseconds")
    }

    pub fn stdout(&self) -> &CapturedProcessStream {
        &self.stdout
    }

    pub fn stderr(&self) -> &CapturedProcessStream {
        &self.stderr
    }

    pub fn stdout_capture_end(&self) -> ProcessCaptureEnd {
        self.stdout_capture_end
    }

    pub fn stderr_capture_end(&self) -> ProcessCaptureEnd {
        self.stderr_capture_end
    }
}

#[derive(Debug)]
pub enum ProcessExecutionError {
    EmptyArgv,
    CancelledBeforeStart,
    BackgroundRequiresStrong,
    BackgroundStartFailed {
        detail: String,
    },
    BackgroundStartupFailed {
        detail: String,
    },
    BackgroundTerminalUnavailable,
    InvalidTerminalSize {
        rows: u16,
        cols: u16,
    },
    TerminalResizeCancelled,
    TerminalWriteCancelled,
    TerminalWriteTimedOut,
    ToolchainPathNotAbsolute {
        name: &'static str,
        path: PathBuf,
    },
    ToolchainWorkspaceOverlap {
        name: &'static str,
        toolchain_path: PathBuf,
        workspace_path: PathBuf,
    },
    StrongSandboxUnavailable,
    StrongNetworkPolicyUnsupported,
    StrongWorkspaceRequiredForCwd,
    InvalidPreviewCapability,
    InvalidWorkspaceSelection {
        detail: String,
    },
    ReferenceDirectoriesRequireStrong,
    ReferenceDirectory(ReferenceDirectoryError),
    Workspace(WorkspaceFsError),
    Io {
        operation: &'static str,
        source: io::Error,
    },
    IoWorkerPanicked,
    StdinTooLarge,
    SessionRequiresNullStdin,
    SessionClosed,
    SessionTerminated(ProcessTermination),
    SessionEof,
    SessionFrameTooLarge {
        maximum_bytes: usize,
    },
}

impl fmt::Display for ProcessExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyArgv => write!(formatter, "process argv is empty"),
            Self::CancelledBeforeStart => write!(formatter, "process was cancelled before start"),
            Self::BackgroundRequiresStrong => write!(
                formatter,
                "background process execution requires the Strong sandbox"
            ),
            Self::BackgroundStartFailed { detail } => {
                write!(formatter, "background process did not start: {detail}")
            }
            Self::BackgroundStartupFailed { detail } => {
                write!(formatter, "background process startup failed: {detail}")
            }
            Self::BackgroundTerminalUnavailable => {
                write!(formatter, "background process does not own a live terminal")
            }
            Self::InvalidTerminalSize { rows, cols } => write!(
                formatter,
                "terminal dimensions must be nonzero (rows: {rows}, cols: {cols})"
            ),
            Self::TerminalResizeCancelled => write!(formatter, "terminal resize was cancelled"),
            Self::TerminalWriteCancelled => write!(formatter, "terminal input was cancelled"),
            Self::TerminalWriteTimedOut => write!(formatter, "terminal input write timed out"),
            Self::ToolchainPathNotAbsolute { name, path } => write!(
                formatter,
                "configured {name} path is not absolute: {}",
                path.display()
            ),
            Self::ToolchainWorkspaceOverlap {
                name,
                toolchain_path,
                workspace_path,
            } => write!(
                formatter,
                "configured {name} root overlaps the Workspace root ({} and {})",
                toolchain_path.display(),
                workspace_path.display()
            ),
            Self::StrongSandboxUnavailable => {
                write!(formatter, "Strong bubblewrap enforcement is unavailable")
            }
            Self::StrongNetworkPolicyUnsupported => write!(
                formatter,
                "Strong sandbox currently supports only denied network access"
            ),
            Self::StrongWorkspaceRequiredForCwd => write!(
                formatter,
                "Strong sandbox cwd requires a Workspace filesystem scope"
            ),
            Self::InvalidPreviewCapability => {
                write!(formatter, "preview bridge capability is invalid")
            }
            Self::InvalidWorkspaceSelection { detail } => {
                write!(formatter, "invalid process Workspace selection: {detail}")
            }
            Self::ReferenceDirectoriesRequireStrong => write!(
                formatter,
                "reference directories require the Strong sandbox"
            ),
            Self::ReferenceDirectory(error) => write!(formatter, "process source roots: {error}"),
            Self::Workspace(error) => write!(formatter, "Workspace process path: {error}"),
            Self::Io { operation, source } => write!(formatter, "{operation}: {source}"),
            Self::IoWorkerPanicked => write!(formatter, "process I/O worker panicked"),
            Self::StdinTooLarge => write!(formatter, "process stdin exceeds its byte bound"),
            Self::SessionRequiresNullStdin => write!(
                formatter,
                "process sessions require ProcessStdin::Null; use ProcessSession::write"
            ),
            Self::SessionClosed => write!(formatter, "process session is closed"),
            Self::SessionTerminated(termination) => {
                write!(formatter, "process session terminated: {termination:?}")
            }
            Self::SessionEof => write!(formatter, "process session stream reached EOF"),
            Self::SessionFrameTooLarge { maximum_bytes } => write!(
                formatter,
                "process session frame exceeds its {maximum_bytes}-byte bound"
            ),
        }
    }
}

impl Error for ProcessExecutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReferenceDirectory(error) => Some(error),
            Self::Workspace(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<WorkspaceFsError> for ProcessExecutionError {
    fn from(error: WorkspaceFsError) -> Self {
        Self::Workspace(error)
    }
}

/// A live, framed process. Protocol stdout is read by the caller; stderr is discarded.
///
/// The session owns the child process and its process group. `write`, `read_line`, and
/// `read_exact` are deliberately bounded operations: a stalled child cannot make any of them
/// wait forever. Callers should invoke `close` when the protocol is finished; dropping a session
/// performs the same cleanup on a best-effort basis.
pub struct ProcessSession {
    child: Option<std::process::Child>,
    process_group: Pid,
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::process::ChildStdout>,
    read_buffer: Vec<u8>,
    termination: Option<ProcessTermination>,
    #[cfg(test)]
    empty_stdout_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}

/// A bounded process write failure paired with the number of bytes accepted
/// by the child stdin before the error. Protocol callers use this to tell a
/// proven pre-send rejection from a request that may have reached its peer.
#[derive(Debug)]
pub struct ProcessSessionWriteError {
    error: ProcessExecutionError,
    bytes_written: usize,
}

impl ProcessSessionWriteError {
    pub fn bytes_written(&self) -> usize {
        self.bytes_written
    }

    pub fn into_error(self) -> ProcessExecutionError {
        self.error
    }
}

impl ProcessSession {
    /// Write all bytes to the live process, subject to `timeout` and `cancellation`.
    ///
    /// A timeout or cancellation does not close the session. This lets a protocol owner make a
    /// final bounded exchange before calling `close`.
    pub fn write(
        &mut self,
        bytes: &[u8],
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessExecutionError> {
        self.write_with_progress(bytes, timeout, cancellation)
            .map_err(ProcessSessionWriteError::into_error)
    }

    /// Write all bytes and report how many the child accepted if the operation
    /// fails. Partial writes are possible even when the final write returns an
    /// error, so callers cannot infer dispatch solely from successful return.
    pub fn write_with_progress(
        &mut self,
        bytes: &[u8],
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessSessionWriteError> {
        let mut written = 0;
        let result = (|| {
            if bytes.len() > MAX_PROCESS_STDIN_BYTES {
                return Err(ProcessExecutionError::StdinTooLarge);
            }
            self.ensure_session_open()?;
            let started = Instant::now();
            if let Some(error) = session_interruption(cancellation, started, timeout) {
                return Err(error);
            }
            if let Some(termination) = self.observe_termination()? {
                return Err(ProcessExecutionError::SessionTerminated(termination));
            }

            while written < bytes.len() {
                if let Some(error) = session_interruption(cancellation, started, timeout) {
                    return Err(error);
                }
                let result = match self.stdin.as_mut() {
                    Some(stdin) => stdin.write(&bytes[written..]),
                    None => return Err(ProcessExecutionError::SessionClosed),
                };
                match result {
                    Ok(0) => return self.stream_eof_error(),
                    Ok(amount) => written += amount,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if let Some(termination) = self.observe_termination()? {
                            return Err(ProcessExecutionError::SessionTerminated(termination));
                        }
                        session_io_pause(timeout.saturating_sub(started.elapsed()));
                    }
                    Err(source) => {
                        return Err(ProcessExecutionError::Io {
                            operation: "write process session stdin",
                            source,
                        });
                    }
                }
            }
            Ok(())
        })();
        result.map_err(|error| ProcessSessionWriteError {
            error,
            bytes_written: written,
        })
    }

    /// Read one newline-terminated stdout frame, including its trailing newline.
    pub fn read_line(
        &mut self,
        maximum_bytes: usize,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Result<Vec<u8>, ProcessExecutionError> {
        self.ensure_session_open()?;
        let started = Instant::now();
        let mut searched_bytes = 0;
        loop {
            if let Some(error) = session_interruption(cancellation, started, timeout) {
                return Err(error);
            }
            if let Some(end) = self.read_buffer[searched_bytes..]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let length = searched_bytes + end + 1;
                if length > maximum_bytes {
                    return Err(ProcessExecutionError::SessionFrameTooLarge { maximum_bytes });
                }
                return Ok(self.read_buffer.drain(..length).collect());
            }
            if self.read_buffer.len() > maximum_bytes {
                return Err(ProcessExecutionError::SessionFrameTooLarge { maximum_bytes });
            }
            searched_bytes = self.read_buffer.len();

            let read_size = SESSION_IO_CHUNK_BYTES
                .min((maximum_bytes - self.read_buffer.len()).saturating_add(1));
            self.read_stdout_chunk(read_size, started, timeout, cancellation)?;
        }
    }

    /// Read exactly `length` bytes from stdout, including arbitrary bytes such as newlines.
    ///
    /// The operation is bounded by `MAX_PROCESS_STDIN_BYTES`, `timeout`, and `cancellation`.
    /// Bytes already prefetched while reading a line are consumed first; any bytes beyond this
    /// frame remain buffered for the next read.
    pub fn read_exact(
        &mut self,
        length: usize,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Result<Vec<u8>, ProcessExecutionError> {
        self.ensure_session_open()?;
        let started = Instant::now();
        if let Some(error) = session_interruption(cancellation, started, timeout) {
            return Err(error);
        }
        if length > MAX_PROCESS_STDIN_BYTES {
            return Err(ProcessExecutionError::SessionFrameTooLarge {
                maximum_bytes: MAX_PROCESS_STDIN_BYTES,
            });
        }

        loop {
            if let Some(error) = session_interruption(cancellation, started, timeout) {
                return Err(error);
            }
            if self.read_buffer.len() >= length {
                return Ok(self.read_buffer.drain(..length).collect());
            }
            let read_size = (length - self.read_buffer.len()).min(SESSION_IO_CHUNK_BYTES);
            self.read_stdout_chunk(read_size, started, timeout, cancellation)?;
        }
    }

    fn read_stdout_chunk(
        &mut self,
        read_size: usize,
        started: Instant,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessExecutionError> {
        debug_assert!(read_size > 0 && read_size <= SESSION_IO_CHUNK_BYTES);
        let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
        loop {
            if let Some(error) = session_interruption(cancellation, started, timeout) {
                return Err(error);
            }
            let result = match self.stdout.as_mut() {
                Some(stdout) => stdout.read(&mut buffer[..read_size]),
                None => return Err(ProcessExecutionError::SessionClosed),
            };
            match result {
                Ok(0) => return self.stream_eof_error(),
                Ok(amount) => {
                    self.read_buffer.extend_from_slice(&buffer[..amount]);
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // This per-session test gate fixes the ordering of a real empty read,
                    // the child's write and exit, and the following real exit poll.
                    #[cfg(test)]
                    if let Some((arrived, resume)) = self.empty_stdout_gate.take() {
                        arrived.send(()).unwrap();
                        resume.recv().unwrap();
                    }
                    let was_terminated = self.termination.is_some();
                    if let Some(termination) = self.observe_termination()? {
                        if was_terminated {
                            return Err(ProcessExecutionError::SessionTerminated(termination));
                        }
                        // The child may have written after the empty read and before exiting.
                        continue;
                    }
                    session_io_pause(timeout.saturating_sub(started.elapsed()));
                }
                Err(source) => {
                    return Err(ProcessExecutionError::Io {
                        operation: "read process session stdout",
                        source,
                    });
                }
            }
        }
    }

    /// Close stdin, allow a cooperative process a short grace period, then kill and reap its
    /// process group. The operation is idempotent after successful cleanup.
    pub fn close(&mut self) -> Result<(), ProcessExecutionError> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };

        // Closing stdin is the protocol's graceful EOF. A child that does not exit within the
        // grace period (including one blocked writing stdout) is terminated below.
        self.stdin.take();
        let started = Instant::now();
        let mut exited = self.termination.is_some();
        let mut first_error = None;
        while !exited && started.elapsed() < SESSION_CLOSE_GRACE {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.termination = Some(ProcessTermination::Exited {
                        code: status.code(),
                    });
                    exited = true;
                }
                Ok(None) => {
                    session_io_pause(SESSION_CLOSE_GRACE.saturating_sub(started.elapsed()));
                }
                Err(source) => {
                    first_error = Some(ProcessExecutionError::Io {
                        operation: "poll process session during close",
                        source,
                    });
                    break;
                }
            }
        }

        // Always signal the group, including after the leader has exited. This mirrors the
        // one-shot process path and terminates the remaining members of this process group.
        if let Err(error) = signal_group(self.process_group)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        if !exited && first_error.is_none() {
            match child.wait() {
                Ok(status) => {
                    self.termination = Some(ProcessTermination::Exited {
                        code: status.code(),
                    });
                    exited = true;
                }
                Err(source) => {
                    first_error = Some(ProcessExecutionError::Io {
                        operation: "reap process session group leader",
                        source,
                    });
                }
            }
        }
        if !exited {
            // Keep the child handle when a platform error prevented reaping.
            return Err(first_error.expect("unreaped session has a cleanup error"));
        }

        self.stdout.take();
        self.child.take();
        first_error.map_or(Ok(()), Err)
    }

    fn ensure_session_open(&self) -> Result<(), ProcessExecutionError> {
        if self.child.is_none() {
            Err(ProcessExecutionError::SessionClosed)
        } else {
            Ok(())
        }
    }

    fn observe_termination(&mut self) -> Result<Option<ProcessTermination>, ProcessExecutionError> {
        if self.termination.is_some() {
            return Ok(self.termination);
        }
        let child = self
            .child
            .as_mut()
            .ok_or(ProcessExecutionError::SessionClosed)?;
        let Some(status) = child
            .try_wait()
            .map_err(|source| ProcessExecutionError::Io {
                operation: "poll process session",
                source,
            })?
        else {
            return Ok(None);
        };
        let termination = ProcessTermination::Exited {
            code: status.code(),
        };
        self.termination = Some(termination);
        signal_group(self.process_group)?;
        Ok(Some(termination))
    }

    fn stream_eof_error<T>(&mut self) -> Result<T, ProcessExecutionError> {
        match self.observe_termination()? {
            Some(termination) => Err(ProcessExecutionError::SessionTerminated(termination)),
            None => Err(ProcessExecutionError::SessionEof),
        }
    }

    fn await_strong_start(
        &mut self,
        mut status_reader: UnixStream,
        intent: &ProcessIntent,
        cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessExecutionError> {
        status_reader
            .set_nonblocking(true)
            .map_err(|source| ProcessExecutionError::Io {
                operation: "make bubblewrap status channel nonblocking",
                source,
            })?;
        let started = Instant::now();
        let mut status_capture = HeadTailCapture::new(SANDBOX_STATUS_LIMIT);
        let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
        loop {
            if let Some(error) = session_interruption(cancellation, started, intent.timeout) {
                return Err(error);
            }
            match status_reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(amount) => {
                    status_capture.push(&buffer[..amount]);
                    if buffer[..amount].contains(&b'\n') {
                        break;
                    }
                    if status_capture.total_bytes > SANDBOX_STATUS_LIMIT {
                        return Err(ProcessExecutionError::StrongSandboxUnavailable);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if self.observe_termination()?.is_some() {
                        return Err(ProcessExecutionError::StrongSandboxUnavailable);
                    }
                    session_io_pause(intent.timeout.saturating_sub(started.elapsed()));
                }
                Err(source) => {
                    return Err(ProcessExecutionError::Io {
                        operation: "read bubblewrap status channel",
                        source,
                    });
                }
            }
        }
        let status = status_capture.finish();
        if !strong_setup_proven(&status) {
            return Err(ProcessExecutionError::StrongSandboxUnavailable);
        }
        self.await_strong_ready(started, intent, cancellation)
    }

    fn await_strong_ready(
        &mut self,
        started: Instant,
        intent: &ProcessIntent,
        cancellation: &ProcessCancellation,
    ) -> Result<(), ProcessExecutionError> {
        let mut offset = 0;
        let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
        loop {
            if let Some(error) = session_interruption(cancellation, started, intent.timeout) {
                return Err(error);
            }
            let result = self
                .stdout
                .as_mut()
                .expect("open process session has piped stdout")
                .read(&mut buffer);
            match result {
                Ok(0) => return Err(ProcessExecutionError::StrongSandboxUnavailable),
                Ok(amount) => {
                    let needed = STRONG_READY.len() - offset;
                    let prefix_bytes = needed.min(amount);
                    if buffer[..prefix_bytes] != STRONG_READY[offset..offset + prefix_bytes] {
                        return Err(ProcessExecutionError::StrongSandboxUnavailable);
                    }
                    offset += prefix_bytes;
                    if amount > prefix_bytes {
                        self.read_buffer
                            .extend_from_slice(&buffer[prefix_bytes..amount]);
                    }
                    if offset == STRONG_READY.len() {
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if self.observe_termination()?.is_some() {
                        return Err(ProcessExecutionError::StrongSandboxUnavailable);
                    }
                    session_io_pause(intent.timeout.saturating_sub(started.elapsed()));
                }
                Err(source) => {
                    return Err(ProcessExecutionError::Io {
                        operation: "read Strong process readiness",
                        source,
                    });
                }
            }
        }
    }
}

impl Drop for ProcessSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn session_io_pause(remaining: Duration) {
    thread::sleep(SUPERVISION_INTERVAL.min(remaining));
}

fn session_interruption(
    cancellation: &ProcessCancellation,
    started: Instant,
    timeout: Duration,
) -> Option<ProcessExecutionError> {
    if cancellation.is_cancelled() {
        Some(ProcessExecutionError::SessionTerminated(
            ProcessTermination::Cancelled,
        ))
    } else if started.elapsed() >= timeout {
        Some(ProcessExecutionError::SessionTerminated(
            ProcessTermination::TimedOut,
        ))
    } else {
        None
    }
}

fn set_nonblocking<T: AsFd + ?Sized>(
    fd: &T,
    operation: &'static str,
) -> Result<(), ProcessExecutionError> {
    let flags = fcntl_getfl(fd).map_err(|error| ProcessExecutionError::Io {
        operation,
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|error| ProcessExecutionError::Io {
        operation,
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })
}

enum BackgroundReadinessFailure {
    CancelledBeforeStart,
    SpawnFailed(String),
    ReadinessFailed(String),
}

impl ManagedWorkspace {
    pub fn process_sandbox_plan(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
    ) -> Result<ProcessSandboxPlan, ProcessExecutionError> {
        if intent.argv.is_empty() {
            return Err(ProcessExecutionError::EmptyArgv);
        }
        if matches!(&intent.stdin, ProcessStdin::Bytes(bytes) if bytes.len() > MAX_PROCESS_STDIN_BYTES)
        {
            return Err(ProcessExecutionError::StdinTooLarge);
        }
        if level == ProcessSandboxLevel::Strong
            && intent.requested_network != ProcessNetworkPolicy::Denied
        {
            return Err(ProcessExecutionError::StrongNetworkPolicyUnsupported);
        }
        if level == ProcessSandboxLevel::Strong
            && intent.requested_filesystem == ProcessFilesystemScope::None
            && intent.cwd.is_some()
        {
            return Err(ProcessExecutionError::StrongWorkspaceRequiredForCwd);
        }
        Ok(ProcessSandboxPlan {
            intent_digest: intent.intent_digest.clone(),
            requested_level: level,
            requested_network: intent.requested_network.clone(),
            requested_filesystem: intent.requested_filesystem,
            max_open_files: (level == ProcessSandboxLevel::Strong).then_some(STRONG_NOFILE_LIMIT),
        })
    }

    fn validate_process_sources<'roots>(
        &self,
        sources: &ProcessExecutionSources<'roots>,
    ) -> Result<&'roots ManagedWorkspace, ProcessExecutionError> {
        let roots = sources.writable_roots();
        if roots.is_empty() {
            return Err(ProcessExecutionError::InvalidWorkspaceSelection {
                detail: "at least one working root must be selected".to_owned(),
            });
        }
        let primary_id = self.binding().workspace_id();
        let linked_count = roots
            .iter()
            .filter(|workspace| workspace.binding().workspace_id() != primary_id)
            .count();
        if linked_count > 1 {
            return Err(ProcessExecutionError::InvalidWorkspaceSelection {
                detail: "at most one linked Workspace is supported".to_owned(),
            });
        }
        for workspace in roots {
            if workspace.binding().workspace_id() == primary_id {
                if workspace.binding() != self.binding() {
                    return Err(ProcessExecutionError::InvalidWorkspaceSelection {
                        detail: "the primary Workspace ID is bound to a different root".to_owned(),
                    });
                }
            } else if !valid_guest_workspace_id(workspace.binding().workspace_id().as_str()) {
                return Err(ProcessExecutionError::InvalidWorkspaceSelection {
                    detail: format!(
                        "linked Workspace ID {:?} is not a safe guest path segment",
                        workspace.binding().workspace_id().as_str()
                    ),
                });
            }
        }
        reject_workspace_overlaps(roots, sources.references())
            .map_err(ProcessExecutionError::ReferenceDirectory)?;
        let cwd_root = roots
            .iter()
            .copied()
            .find(|workspace| workspace.binding().workspace_id() == sources.cwd_workspace_id())
            .ok_or_else(|| ProcessExecutionError::InvalidWorkspaceSelection {
                detail: format!(
                    "cwd Workspace ID {:?} is not among the selected roots",
                    sources.cwd_workspace_id().as_str()
                ),
            })?;
        if let Some(toolchains) = &self.process_toolchains {
            for workspace in roots
                .iter()
                .copied()
                .filter(|workspace| workspace.binding() != self.binding())
            {
                toolchains.reject_workspace_overlap(&workspace.root)?;
            }
        }
        Ok(cwd_root)
    }

    fn duplicate_workspace_mounts(
        &self,
        intent: &ProcessIntent,
        sources: &ProcessExecutionSources<'_>,
    ) -> Result<Vec<WorkspaceMount>, ProcessExecutionError> {
        if intent.requested_filesystem == ProcessFilesystemScope::None {
            return Ok(Vec::new());
        }
        let primary_id = self.binding().workspace_id();
        let roots = sources.writable_roots();
        let mut mounts = Vec::with_capacity(roots.len());
        for workspace in roots {
            let fd = dup(&workspace.root).map_err(|error| ProcessExecutionError::Io {
                operation: "duplicate anchored Workspace handle for bubblewrap",
                source: io::Error::from_raw_os_error(error.raw_os_error()),
            })?;
            mounts.push(WorkspaceMount {
                fd,
                guest_path: workspace_guest_root(workspace.binding().workspace_id(), primary_id),
                sibling_alias: None,
            });
        }
        // Keep both established guest paths. Only selected siblings need ../<name>.
        if let [first, second] = roots {
            let first_path = proc_fd_path(&first.root, "resolve first selected root")?;
            let second_path = proc_fd_path(&second.root, "resolve second selected root")?;
            if first_path.parent() == second_path.parent() {
                for (mount, path) in mounts.iter_mut().zip([first_path, second_path]) {
                    mount.sibling_alias = sibling_alias(&mount.guest_path, &path);
                }
            }
        }
        Ok(mounts)
    }

    pub fn execute_process(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
        output_callback: impl Fn(ProcessOutputChunk) + Send + Sync + 'static,
    ) -> Result<ProcessOutput, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.execute_process_with_sources(intent, level, cancellation, &sources, output_callback)
    }

    /// Execute a process using the writable roots and references selected for this call.
    pub fn execute_process_with_sources(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        output_callback: impl Fn(ProcessOutputChunk) + Send + Sync + 'static,
    ) -> Result<ProcessOutput, ProcessExecutionError> {
        let plan = self.process_sandbox_plan(intent, level)?;
        if level != ProcessSandboxLevel::Strong && !sources.references().is_empty() {
            return Err(ProcessExecutionError::ReferenceDirectoriesRequireStrong);
        }
        let cwd_root = if level == ProcessSandboxLevel::Guarded {
            Some(self.validate_process_sources(sources)?)
        } else {
            None
        };
        if cancellation.is_cancelled() {
            return Err(ProcessExecutionError::CancelledBeforeStart);
        }
        let output_callback: ProcessOutputCallback = Arc::new(output_callback);
        match level {
            ProcessSandboxLevel::Strong => {
                self.execute_strong(intent, cancellation, plan, sources, output_callback)
            }
            ProcessSandboxLevel::Guarded => {
                let cwd = cwd_root
                    .expect("Guarded process validated its selected cwd root")
                    .open_directory_handle(intent.cwd.as_ref())?;
                execute_guarded(intent, cancellation, cwd, plan, output_callback)
            }
        }
    }

    /// Start a background process while retaining the owner's cancellation
    /// source through spawn and Strong readiness. The returned handle keeps
    /// supervision and bounded capture alive after this call returns. For
    /// this background API only, a zero timeout removes the runtime deadline;
    /// Strong readiness remains bounded.
    pub fn start_background_process(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.start_background_process_with_sources(
            intent,
            level,
            external_cancellation,
            &sources,
            None,
        )
    }

    /// Start a background process using the writable roots and references selected for this call.
    /// When supervision produces an output, `on_terminal` runs once with that output before the
    /// terminal state is published. Startup and supervision errors do not invoke it.
    pub fn start_background_process_with_sources(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        on_terminal: Option<BackgroundProcessTerminalObserver>,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        self.start_background_process_inner(
            intent,
            level,
            external_cancellation,
            sources,
            None,
            false,
            on_terminal,
        )
    }

    /// Start a Strong Workspace background process attached to a private PTY.
    /// The PTY master remains owned by the returned handle and its supervisor.
    pub fn start_background_terminal_process(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.start_background_terminal_process_with_sources(
            intent,
            level,
            external_cancellation,
            &sources,
        )
    }

    /// Start a background PTY process using the sources selected for this call.
    pub fn start_background_terminal_process_with_sources(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        self.start_background_process_inner(
            intent,
            level,
            external_cancellation,
            sources,
            None,
            true,
            None,
        )
    }

    /// Start a Strong Workspace background application with the fixed private preview bridge.
    pub fn start_background_preview_process(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
        preview: &ProcessPreviewCapability,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.start_background_preview_process_with_sources(
            intent,
            level,
            external_cancellation,
            &sources,
            preview,
        )
    }

    /// Start a Strong background preview process using the sources selected for this call.
    pub fn start_background_preview_process_with_sources(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        preview: &ProcessPreviewCapability,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        if preview.role != PreviewRole::Application {
            return Err(ProcessExecutionError::InvalidPreviewCapability);
        }
        self.start_background_process_inner(
            intent,
            level,
            external_cancellation,
            sources,
            Some(preview),
            false,
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Background supervision needs the selected sources, launch mode, and terminal callback."
    )]
    fn start_background_process_inner(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        external_cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        preview: Option<&ProcessPreviewCapability>,
        terminal: bool,
        on_terminal: Option<BackgroundProcessTerminalObserver>,
    ) -> Result<BackgroundProcessHandle, ProcessExecutionError> {
        let plan = self.process_sandbox_plan(intent, level).map_err(|error| {
            ProcessExecutionError::BackgroundStartFailed {
                detail: error.to_string(),
            }
        })?;
        if level != ProcessSandboxLevel::Strong {
            return Err(ProcessExecutionError::BackgroundRequiresStrong);
        }
        if terminal && !matches!(intent.stdin, ProcessStdin::Null) {
            return Err(ProcessExecutionError::SessionRequiresNullStdin);
        }
        if terminal && preview.is_some() {
            return Err(ProcessExecutionError::InvalidPreviewCapability);
        }
        if preview.is_some()
            && (intent.requested_filesystem != ProcessFilesystemScope::WorkspaceReadWrite
                || intent.requested_network != ProcessNetworkPolicy::Denied)
        {
            return Err(ProcessExecutionError::BackgroundStartFailed {
                detail: "preview application requires Strong Workspace read-write scope with denied network".to_owned(),
            });
        }
        let preparation = (if terminal {
            self.prepare_strong_terminal_command(intent, sources)
        } else {
            self.prepare_strong_command(intent, Stdio::null(), preview, sources, STRONG_TMPFS_BYTES)
        })
        .map_err(|error| ProcessExecutionError::BackgroundStartFailed {
            detail: error.to_string(),
        })?;
        let terminal_stdin = preparation
            .terminal_master
            .as_ref()
            .map(|master| {
                let writer =
                    duplicate_cloexec(master, "duplicate background PTY master for input")?;
                let writer = File::from(writer);
                set_nonblocking(&writer, "make background terminal stdin nonblocking")?;
                Ok::<_, ProcessExecutionError>(Mutex::new(writer))
            })
            .transpose()?;
        let cancellation = ProcessCancellation::default();
        let inner = Arc::new(BackgroundProcessInner {
            state: Mutex::new(BackgroundProcessState {
                sandbox_plan: plan.clone(),
                stdout: HeadTailCapture::new(intent.capture_limit_bytes),
                stderr: HeadTailCapture::new(intent.capture_limit_bytes),
                termination: None,
                complete: false,
                terminal,
            }),
            cancellation: cancellation.clone(),
            terminal_stdin,
        });
        let worker_inner = Arc::clone(&inner);
        let worker_cancellation = cancellation.clone();
        let worker_external_cancellation = external_cancellation.clone();
        let worker_preview = preview.cloned();
        let timeout = intent.timeout;
        let capture_limit = intent.capture_limit_bytes;
        let (ready_sender, ready_receiver) =
            sync_channel::<Result<(), BackgroundReadinessFailure>>(1);
        let join = thread::spawn(move || {
            let StrongProcessPreparation {
                mut command,
                inherited_fds,
                status_channel: (mut status_reader, status_writer),
                terminal_master,
            } = preparation;
            if worker_external_cancellation.is_cancelled() {
                let error = ProcessExecutionError::CancelledBeforeStart;
                let _ = ready_sender.send(Err(BackgroundReadinessFailure::CancelledBeforeStart));
                return Err(error);
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(source) => {
                    let error = ProcessExecutionError::BackgroundStartFailed {
                        detail: source.to_string(),
                    };
                    let _ = ready_sender.send(Err(BackgroundReadinessFailure::SpawnFailed(
                        error.to_string(),
                    )));
                    return Err(error);
                }
            };
            // `Command` owns the configured slave stdio handles as well as the
            // child. Close the parent's copies immediately; otherwise keeping
            // this local alive can prevent PTY-master EOF after the task exits.
            drop(command);
            let started = Instant::now();
            drop(inherited_fds);
            let process_group = Pid::from_child(&child);
            drop(status_writer);
            let mut initial_stdout = HeadTailCapture::new(capture_limit);
            let mut initial_stderr = HeadTailCapture::new(capture_limit);
            let output = if let Some(terminal_master) = terminal_master {
                let mut terminal_reader = TerminalMasterReader {
                    file: terminal_master,
                    block_on_empty: false,
                };
                await_background_strong_ready(
                    &mut child,
                    &mut terminal_reader,
                    None,
                    &mut status_reader,
                    timeout,
                    &mut initial_stdout,
                    &mut initial_stderr,
                    started,
                    &worker_cancellation,
                    &worker_external_cancellation,
                    STRONG_TERMINAL_READY,
                    true,
                    None,
                )
                .map(|exit| (BackgroundOutputReader::Terminal(terminal_reader.file), exit))
            } else {
                let mut stdout = child
                    .stdout
                    .take()
                    .expect("background process stdout is piped");
                let mut stderr = child
                    .stderr
                    .take()
                    .expect("background process stderr is piped");
                await_background_strong_ready(
                    &mut child,
                    &mut stdout,
                    Some(&mut stderr),
                    &mut status_reader,
                    timeout,
                    &mut initial_stdout,
                    &mut initial_stderr,
                    started,
                    &worker_cancellation,
                    &worker_external_cancellation,
                    STRONG_READY,
                    false,
                    worker_preview.as_ref(),
                )
                .map(|exit| (BackgroundOutputReader::Pipes { stdout, stderr }, exit))
            };
            let (output, observed_exit) = match output {
                Ok(output) => output,
                Err(error) => {
                    let detail = match &error {
                        ProcessExecutionError::BackgroundStartupFailed { detail } => detail.clone(),
                        _ => error.to_string(),
                    };
                    let _ =
                        ready_sender.send(Err(BackgroundReadinessFailure::ReadinessFailed(detail)));
                    return Err(error);
                }
            };
            // The shared capture keeps the live snapshot current for the
            // lifetime of the task.  Keep a separate readiness snapshot for
            // the terminal merge: using the shared capture here would append
            // the post-readiness stream a second time.
            let monitor_initial_stdout = initial_stdout.clone();
            {
                let mut state = worker_inner
                    .state
                    .lock()
                    .expect("background process state lock poisoned");
                state.stdout = initial_stdout;
                state.stderr = initial_stderr.clone();
            }
            let monitor_initial_stderr = initial_stderr.clone();
            if ready_sender.send(Ok(())).is_err() {
                worker_cancellation.cancel();
            }
            monitor_background_process_with_output(
                child,
                process_group,
                observed_exit,
                output,
                status_reader,
                timeout,
                capture_limit,
                started,
                worker_inner,
                worker_external_cancellation,
                monitor_initial_stdout,
                monitor_initial_stderr,
                on_terminal,
            )
        });
        match ready_receiver.recv() {
            Ok(Ok(())) => {}
            Ok(Err(BackgroundReadinessFailure::CancelledBeforeStart)) => {
                let _ = join.join();
                return Err(ProcessExecutionError::CancelledBeforeStart);
            }
            Ok(Err(BackgroundReadinessFailure::SpawnFailed(detail))) => {
                let _ = join.join();
                return Err(ProcessExecutionError::BackgroundStartFailed { detail });
            }
            Ok(Err(BackgroundReadinessFailure::ReadinessFailed(detail))) => {
                let _ = join.join();
                return Err(ProcessExecutionError::BackgroundStartupFailed { detail });
            }
            Err(_) => {
                let _ = join.join();
                return Err(ProcessExecutionError::BackgroundStartupFailed {
                    detail: "background supervisor exited before readiness".to_owned(),
                });
            }
        }
        Ok(BackgroundProcessHandle {
            inner,
            join: Mutex::new(BackgroundProcessJoin {
                worker: Some(join),
                result: None,
            }),
            join_ready: Condvar::new(),
        })
    }

    /// Start a bidirectional process whose stdin remains open until the returned session is
    /// closed. The intent must use `ProcessStdin::Null`; bytes are supplied through
    /// `ProcessSession::write` so a protocol can exchange multiple framed requests.
    pub fn start_process_session(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.start_process_session_with_sources(intent, level, cancellation, &sources)
    }

    /// Start a bidirectional process with a private 512 MiB `/tmp` tmpfs under Strong.
    /// The intent and session lifecycle match [`Self::start_process_session`]. Guarded sessions
    /// retain host filesystem semantics.
    pub fn start_process_session_with_extended_tmpfs(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.start_process_session_inner(
            intent,
            level,
            cancellation,
            &sources,
            STRONG_EXTENDED_TMPFS_BYTES,
        )
    }

    /// Start a bidirectional process using the writable roots and references selected for this
    /// call. Guarded sessions retain host filesystem semantics.
    pub fn start_process_session_with_sources(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        self.start_process_session_inner(intent, level, cancellation, sources, STRONG_TMPFS_BYTES)
    }

    fn start_process_session_inner(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        tmpfs_bytes: u64,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        self.process_sandbox_plan(intent, level)?;
        if level != ProcessSandboxLevel::Strong && !sources.references().is_empty() {
            return Err(ProcessExecutionError::ReferenceDirectoriesRequireStrong);
        }
        let cwd_root = if level == ProcessSandboxLevel::Guarded {
            Some(self.validate_process_sources(sources)?)
        } else {
            None
        };
        if !matches!(intent.stdin, ProcessStdin::Null) {
            return Err(ProcessExecutionError::SessionRequiresNullStdin);
        }
        if cancellation.is_cancelled() {
            return Err(ProcessExecutionError::CancelledBeforeStart);
        }
        match level {
            ProcessSandboxLevel::Guarded => {
                let cwd = cwd_root
                    .expect("Guarded session validated its selected cwd root")
                    .open_directory_handle(intent.cwd.as_ref())?;
                let mut command = Command::new(&intent.argv[0]);
                command
                    .args(&intent.argv[1..])
                    .current_dir(format!("/proc/self/fd/{}", cwd.as_raw_fd()))
                    .env_clear()
                    .envs(&intent.environment)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0);
                spawn_process_session(&mut command, Vec::new(), None, intent, cancellation, false)
            }
            ProcessSandboxLevel::Strong => {
                self.start_strong_session(intent, cancellation, sources, tmpfs_bytes)
            }
        }
    }

    /// Start an RO Workspace stdio MCP process with its fixed preview listener and artifact bind.
    pub fn start_process_session_with_preview(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
        preview: &ProcessPreviewCapability,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        let roots = [self];
        let sources = ProcessExecutionSources::new(&roots, &[], self.binding().workspace_id());
        self.start_process_session_with_preview_and_sources(
            intent,
            level,
            cancellation,
            &sources,
            preview,
        )
    }

    /// Start a Strong stdio MCP process with its fixed preview listener and the sources selected
    /// for this call.
    pub fn start_process_session_with_preview_and_sources(
        &self,
        intent: &ProcessIntent,
        level: ProcessSandboxLevel,
        cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        preview: &ProcessPreviewCapability,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        self.process_sandbox_plan(intent, level)?;
        if level != ProcessSandboxLevel::Strong
            || preview.role != PreviewRole::StdioMcp
            || intent.requested_filesystem != ProcessFilesystemScope::WorkspaceReadOnly
            || intent.requested_network != ProcessNetworkPolicy::Denied
            || !matches!(intent.stdin, ProcessStdin::Null)
        {
            return Err(ProcessExecutionError::InvalidPreviewCapability);
        }
        if cancellation.is_cancelled() {
            return Err(ProcessExecutionError::CancelledBeforeStart);
        }
        let StrongProcessPreparation {
            mut command,
            inherited_fds,
            status_channel,
            ..
        } = self.prepare_strong_command(
            intent,
            Stdio::piped(),
            Some(preview),
            sources,
            STRONG_TMPFS_BYTES,
        )?;
        spawn_process_session(
            &mut command,
            inherited_fds,
            Some(status_channel),
            intent,
            cancellation,
            false,
        )
    }

    fn prepare_strong_command(
        &self,
        intent: &ProcessIntent,
        stdin: Stdio,
        preview: Option<&ProcessPreviewCapability>,
        sources: &ProcessExecutionSources<'_>,
        tmpfs_bytes: u64,
    ) -> Result<StrongProcessPreparation, ProcessExecutionError> {
        self.prepare_strong_command_inner(intent, stdin, preview, None, None, sources, tmpfs_bytes)
    }

    fn prepare_strong_terminal_command(
        &self,
        intent: &ProcessIntent,
        sources: &ProcessExecutionSources<'_>,
    ) -> Result<StrongProcessPreparation, ProcessExecutionError> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
            .map_err(|error| ProcessExecutionError::Io {
                operation: "open background PTY master",
                source: io::Error::from_raw_os_error(error.raw_os_error()),
            })?;
        grantpt(&master).map_err(|error| ProcessExecutionError::Io {
            operation: "grant background PTY slave access",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })?;
        unlockpt(&master).map_err(|error| ProcessExecutionError::Io {
            operation: "unlock background PTY slave",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })?;
        let slave = ioctl_tiocgptpeer(
            &master,
            OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
        )
        .map_err(|error| ProcessExecutionError::Io {
            operation: "open background PTY slave",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })?;
        tcsetwinsize(
            &slave,
            Winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .map_err(|error| ProcessExecutionError::Io {
            operation: "set background PTY dimensions",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })?;
        let master = File::from(master);
        set_nonblocking(&master, "make background PTY master nonblocking")?;
        let slave = File::from(slave);
        let stdin = duplicate_cloexec(&slave, "duplicate background PTY slave for stdin")?;
        self.prepare_strong_command_inner(
            intent,
            Stdio::from(stdin),
            None,
            Some(&slave),
            Some(master),
            sources,
            STRONG_TMPFS_BYTES,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_strong_command_inner(
        &self,
        intent: &ProcessIntent,
        stdin: Stdio,
        preview: Option<&ProcessPreviewCapability>,
        terminal_slave: Option<&File>,
        terminal_master: Option<File>,
        sources: &ProcessExecutionSources<'_>,
        tmpfs_bytes: u64,
    ) -> Result<StrongProcessPreparation, ProcessExecutionError> {
        let cwd_root = self.validate_process_sources(sources)?;
        if intent.cwd.is_some() {
            cwd_root.open_directory_handle(intent.cwd.as_ref())?;
        }

        let workspace_mounts = self.duplicate_workspace_mounts(intent, sources)?;
        let git_mount = if let Some(git) = &sources.git_worktree {
            if intent.requested_filesystem != ProcessFilesystemScope::WorkspaceReadOnly
                || intent.argv.first().map(String::as_str) != Some("/usr/bin/git")
                || cwd_root.binding() != self.binding()
            {
                return Err(ProcessExecutionError::InvalidWorkspaceSelection {
                    detail: "the worktree registration is restricted to read-only Git queries"
                        .to_owned(),
                });
            }
            let fd = dup(&git.common).map_err(|e| ProcessExecutionError::Io {
                operation: "duplicate Git common directory",
                source: io::Error::from_raw_os_error(e.raw_os_error()),
            })?;
            Some((fd, git.name.as_str()))
        } else {
            None
        };
        let alternatives_fd = open_system_alternatives()?;
        let toolchain_mounts = self
            .process_toolchains
            .as_ref()
            .map_or_else(|| Ok(Vec::new()), ProcessToolchains::duplicate_mounts)?;
        let reference_mounts = duplicate_reference_mounts(sources.references())?;
        let preview_mounts = preview.map(duplicate_preview_mounts).transpose()?;
        let (status_reader, status_writer) =
            UnixStream::pair().map_err(|source| ProcessExecutionError::Io {
                operation: "create bubblewrap status channel",
                source,
            })?;
        fcntl_setfd(&status_writer, FdFlags::empty()).map_err(|error| {
            ProcessExecutionError::Io {
                operation: "make bubblewrap status channel inheritable",
                source: io::Error::from_raw_os_error(error.raw_os_error()),
            }
        })?;

        let command = strong_command(
            intent,
            &workspace_mounts,
            git_mount.as_ref(),
            self.binding().workspace_id(),
            sources.cwd_workspace_id(),
            alternatives_fd.as_ref(),
            &toolchain_mounts,
            &reference_mounts,
            preview,
            preview_mounts.as_ref(),
            &status_writer,
            stdin,
            terminal_slave,
            tmpfs_bytes,
        )?;
        let mut inherited_fds = Vec::with_capacity(
            workspace_mounts.len() + 2 + toolchain_mounts.len() + reference_mounts.len() + 3,
        );
        inherited_fds.extend(workspace_mounts.into_iter().map(|mount| mount.fd));
        if let Some((fd, _)) = git_mount {
            inherited_fds.push(fd);
        }
        if let Some(alternatives_fd) = alternatives_fd {
            inherited_fds.push(alternatives_fd);
        }
        inherited_fds.extend(toolchain_mounts.into_iter().map(|mount| mount.fd));
        inherited_fds.extend(reference_mounts.into_iter().map(|mount| mount.fd));
        if let Some(preview_mounts) = preview_mounts {
            inherited_fds.push(preview_mounts.runtime_directory);
            if let Some(artifact_directory) = preview_mounts.artifact_directory {
                inherited_fds.push(artifact_directory);
            }
            inherited_fds.push(preview_mounts.helper_binary);
        }
        Ok(StrongProcessPreparation {
            command,
            inherited_fds,
            status_channel: (status_reader, status_writer),
            terminal_master,
        })
    }

    fn start_strong_session(
        &self,
        intent: &ProcessIntent,
        cancellation: &ProcessCancellation,
        sources: &ProcessExecutionSources<'_>,
        tmpfs_bytes: u64,
    ) -> Result<ProcessSession, ProcessExecutionError> {
        let StrongProcessPreparation {
            mut command,
            inherited_fds,
            status_channel,
            ..
        } = self.prepare_strong_command(intent, Stdio::piped(), None, sources, tmpfs_bytes)?;
        spawn_process_session(
            &mut command,
            inherited_fds,
            Some(status_channel),
            intent,
            cancellation,
            false,
        )
    }

    fn execute_strong(
        &self,
        intent: &ProcessIntent,
        cancellation: &ProcessCancellation,
        plan: ProcessSandboxPlan,
        sources: &ProcessExecutionSources<'_>,
        output_callback: ProcessOutputCallback,
    ) -> Result<ProcessOutput, ProcessExecutionError> {
        let StrongProcessPreparation {
            mut command,
            inherited_fds,
            status_channel,
            ..
        } = self.prepare_strong_command(
            intent,
            stdin_policy(&intent.stdin),
            None,
            sources,
            STRONG_TMPFS_BYTES,
        )?;
        execute_command(
            &mut command,
            intent,
            cancellation,
            plan,
            inherited_fds,
            Some(status_channel),
            output_callback,
        )
    }
}

fn execute_guarded(
    intent: &ProcessIntent,
    cancellation: &ProcessCancellation,
    cwd: File,
    plan: ProcessSandboxPlan,
    output_callback: ProcessOutputCallback,
) -> Result<ProcessOutput, ProcessExecutionError> {
    let mut command = Command::new(&intent.argv[0]);
    command
        .args(&intent.argv[1..])
        .current_dir(format!("/proc/self/fd/{}", cwd.as_raw_fd()))
        .env_clear()
        .envs(&intent.environment)
        .stdin(stdin_policy(&intent.stdin))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    execute_command(
        &mut command,
        intent,
        cancellation,
        plan,
        Vec::new(),
        None,
        output_callback,
    )
}

fn spawn_process_session(
    command: &mut Command,
    inherited_fds: Vec<OwnedFd>,
    status_channel: Option<(UnixStream, UnixStream)>,
    intent: &ProcessIntent,
    cancellation: &ProcessCancellation,
    inherit_stderr: bool,
) -> Result<ProcessSession, ProcessExecutionError> {
    // There is no stderr consumer for protocol sessions. Routing it directly to null also
    // avoids a drain thread waiting for a detached descendant to close an inherited pipe.
    if !inherit_stderr {
        command.stderr(Stdio::null());
    }
    let mut child = command.spawn().map_err(|source| {
        if status_channel.is_some() {
            ProcessExecutionError::StrongSandboxUnavailable
        } else {
            ProcessExecutionError::Io {
                operation: "spawn process session",
                source,
            }
        }
    })?;
    drop(inherited_fds);
    let process_group = Pid::from_child(&child);
    let stdin = child
        .stdin
        .take()
        .expect("piped process session stdin is available");
    let stdout = child
        .stdout
        .take()
        .expect("piped process session stdout is available");
    let mut session = ProcessSession {
        child: Some(child),
        process_group,
        stdin: Some(stdin),
        stdout: Some(stdout),
        read_buffer: Vec::new(),
        termination: None,
        #[cfg(test)]
        empty_stdout_gate: None,
    };
    set_nonblocking(
        session
            .stdin
            .as_ref()
            .expect("open process session has piped stdin"),
        "make process session stdin nonblocking",
    )?;
    set_nonblocking(
        session
            .stdout
            .as_ref()
            .expect("open process session has piped stdout"),
        "make process session stdout nonblocking",
    )?;

    if let Some((status_reader, status_writer)) = status_channel {
        // The writer is inherited by bubblewrap solely for --json-status-fd. The parent must
        // close its copy so the status channel has only the sandbox-owned writer.
        drop(status_writer);
        session.await_strong_start(status_reader, intent, cancellation)?;
    }
    Ok(session)
}

fn duplicate_cloexec<Fd: AsFd>(
    fd: Fd,
    operation: &'static str,
) -> Result<OwnedFd, ProcessExecutionError> {
    fcntl_dupfd_cloexec(fd, 0).map_err(|error| ProcessExecutionError::Io {
        operation,
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })
}

// Keep the sandbox mount descriptors explicit at this boundary: each optional FD has a distinct
// mount role, and collecting them into an options wrapper would obscure the bubblewrap contract.
#[allow(clippy::too_many_arguments)]
fn strong_command(
    intent: &ProcessIntent,
    workspace_mounts: &[WorkspaceMount],
    git_mount: Option<&(OwnedFd, &str)>,
    primary_workspace_id: &WorkspaceId,
    cwd_workspace_id: &WorkspaceId,
    alternatives_fd: Option<&OwnedFd>,
    toolchain_mounts: &[ToolchainMount],
    reference_mounts: &[ReferenceMount],
    preview: Option<&ProcessPreviewCapability>,
    preview_mounts: Option<&StrongPreviewMounts>,
    status_writer: &UnixStream,
    stdin: Stdio,
    terminal_slave: Option<&File>,
    tmpfs_bytes: u64,
) -> Result<Command, ProcessExecutionError> {
    let terminal = terminal_slave.is_some();
    let mut command = Command::new(BUBBLEWRAP);
    command
        .args([
            "--unshare-user",
            "--uid",
            "0",
            "--gid",
            "0",
            "--unshare-pid",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--hostname",
            "codepursuit",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
        ])
        .arg("--json-status-fd")
        .arg(status_writer.as_raw_fd().to_string());
    if workspace_mounts
        .iter()
        .any(|mount| mount.guest_path != SANDBOX_WORKSPACE)
    {
        command.args(["--dir", "/workspaces"]);
    }
    for mount in workspace_mounts {
        if mount.guest_path != SANDBOX_WORKSPACE {
            command.arg("--dir").arg(&mount.guest_path);
        }
        command
            .arg(match intent.requested_filesystem {
                ProcessFilesystemScope::WorkspaceReadOnly => "--ro-bind-fd",
                ProcessFilesystemScope::WorkspaceReadWrite => "--bind-fd",
                ProcessFilesystemScope::None => unreachable!("Workspace fd follows its scope"),
            })
            .arg(mount.fd.as_raw_fd().to_string())
            .arg(&mount.guest_path);
    }
    for mount in workspace_mounts {
        if let Some(alias) = &mount.sibling_alias
            && !workspace_mounts
                .iter()
                .any(|m| alias == Path::new(&m.guest_path))
        {
            command.arg("--symlink").arg(&mount.guest_path).arg(alias);
        }
    }
    command
        .args(["--proc", "/proc", "--dev", "/dev", "--size"])
        .arg(tmpfs_bytes.to_string())
        .args(["--tmpfs", "/tmp", "--dir", PROCESS_HOME, "--clearenv"]);
    if alternatives_fd.is_some() {
        command.args(["--dir", "/etc"]);
    }
    if !toolchain_mounts.is_empty() {
        command.args(["--dir", "/toolchains"]);
        command.arg("--dir").arg(CARGO_HOME);
    }
    if !reference_mounts.is_empty() {
        command.args(["--dir", SANDBOX_REFERENCES]);
    }
    if toolchain_mounts
        .iter()
        .any(|mount| mount.guest_path == CARGO_REGISTRY_GUEST_ROOT)
    {
        // The parent directory is created above; the cache itself is then replaced by a
        // read-only mount.
        command.arg("--dir").arg(CARGO_REGISTRY_GUEST_ROOT);
    }
    if let Some(alternatives_fd) = alternatives_fd {
        command
            .args(["--ro-bind-fd", &alternatives_fd.as_raw_fd().to_string()])
            .arg("/etc/alternatives");
    }
    for mount in toolchain_mounts {
        command
            .args(["--ro-bind-fd", &mount.fd.as_raw_fd().to_string()])
            .arg(mount.guest_path);
    }
    for mount in reference_mounts {
        command
            .args(["--ro-bind-fd", &mount.fd.as_raw_fd().to_string()])
            .arg(format!("{SANDBOX_REFERENCES}/{}", mount.id));
    }
    if let (Some(preview), Some(mounts)) = (preview, preview_mounts) {
        command
            .args(["--dir", "/run", "--dir", "/run/codepursuit-preview"])
            .args([
                match preview.role {
                    PreviewRole::Application => "--bind-fd",
                    PreviewRole::StdioMcp => "--ro-bind-fd",
                },
                &mounts.runtime_directory.as_raw_fd().to_string(),
                "/run/codepursuit-preview",
            ])
            .args([
                "--ro-bind-fd",
                &mounts.helper_binary.as_raw_fd().to_string(),
                "/run/codepursuit-preview-role",
            ]);
        if let Some(artifact_directory) = &mounts.artifact_directory {
            command
                .args(["--dir", "/run/codepursuit-preview-artifacts"])
                .args([
                    "--bind-fd",
                    &artifact_directory.as_raw_fd().to_string(),
                    "/run/codepursuit-preview-artifacts",
                ]);
        }
    }
    for (name, value) in &intent.environment {
        command.args(["--setenv", name, value]);
    }
    if let Some((fd, name)) = git_mount {
        command
            .arg("--ro-bind-fd")
            .arg(fd.as_raw_fd().to_string())
            .arg("/git-common")
            .args(["--setenv", "GIT_COMMON_DIR", "/git-common"])
            .args(["--setenv", "GIT_DIR"])
            .arg(format!("/git-common/worktrees/{name}"))
            .args(["--setenv", "GIT_WORK_TREE", SANDBOX_WORKSPACE]);
    }
    command
        .arg("--chdir")
        .arg(strong_cwd(intent, primary_workspace_id, cwd_workspace_id))
        .arg("--");
    command
        .arg(PRLIMIT)
        .arg(format!(
            "--nofile={STRONG_NOFILE_LIMIT}:{STRONG_NOFILE_LIMIT}"
        ))
        .arg("--")
        .args([
            "/bin/sh",
            "-c",
            "terminal=\"$3\"; if [ \"$1\" = 1 ]; then export PWD=\"$2\"; else unset PWD; fi; shift 3; if [ \"$terminal\" = 1 ]; then exec /usr/bin/setsid --ctty --wait -- /bin/sh -c 'printf CODEPURSUIT_STRONG_TERMINAL_READY_V1; exec \"$@\"' codepursuit-terminal-entry \"$@\"; else printf 'CODEPURSUIT_STRONG_READY_V1\\n'; exec \"$@\"; fi",
            "codepursuit-strong-entry",
        ])
        .arg(if intent.environment.contains_key("PWD") {
            "1"
        } else {
            "0"
        })
        .arg(intent.environment.get("PWD").map_or("", String::as_str))
        .arg(if terminal { "1" } else { "0" })
        .current_dir("/")
        .env_clear()
        .stdin(stdin);
    if let Some(slave) = terminal_slave {
        let stdout = duplicate_cloexec(slave, "duplicate background PTY slave for stdout")?;
        let stderr = duplicate_cloexec(slave, "duplicate background PTY slave for stderr")?;
        command
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
    } else {
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
    }
    if let Some(preview) = preview {
        command
            .arg("/run/codepursuit-preview-role")
            .arg("__internal-preview-role")
            .arg(match preview.role {
                PreviewRole::Application => "app",
                PreviewRole::StdioMcp => "mcp",
            })
            .arg(preview.port.get().to_string())
            .arg("--")
            .args(&intent.argv);
    } else {
        command.args(&intent.argv);
    }
    Ok(command)
}

fn duplicate_preview_mounts(
    preview: &ProcessPreviewCapability,
) -> Result<StrongPreviewMounts, ProcessExecutionError> {
    let runtime_directory =
        dup(preview.runtime_directory.as_ref()).map_err(|error| ProcessExecutionError::Io {
            operation: "duplicate preview channel directory",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        })?;
    let artifact_directory = preview
        .artifact_directory
        .as_ref()
        .map(|directory| {
            dup(directory.as_ref()).map_err(|error| ProcessExecutionError::Io {
                operation: "duplicate preview artifact directory",
                source: io::Error::from_raw_os_error(error.raw_os_error()),
            })
        })
        .transpose()?;
    let executable = std::env::current_exe().map_err(|source| ProcessExecutionError::Io {
        operation: "locate CodePursuit preview relay executable",
        source,
    })?;
    let executable = executable
        .canonicalize()
        .map_err(|source| ProcessExecutionError::Io {
            operation: "resolve CodePursuit preview relay executable",
            source,
        })?;
    let helper_binary = open(
        &executable,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|error| ProcessExecutionError::Io {
        operation: "open CodePursuit preview relay executable",
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })?;
    // Bubblewrap receives this descriptor with --ro-bind-fd. Keep the opened
    // executable anchored, but pass an inheritable duplicate across exec just
    // like the other descriptors in StrongProcessPreparation.
    let helper_binary = dup(&helper_binary).map_err(|error| ProcessExecutionError::Io {
        operation: "duplicate CodePursuit preview relay executable for bubblewrap",
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })?;
    let stat = rustix::fs::fstat(&helper_binary).map_err(|error| ProcessExecutionError::Io {
        operation: "stat CodePursuit preview relay executable",
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
        return Err(ProcessExecutionError::InvalidPreviewCapability);
    }
    Ok(StrongPreviewMounts {
        runtime_directory,
        artifact_directory,
        helper_binary,
    })
}

fn open_system_alternatives() -> Result<Option<OwnedFd>, ProcessExecutionError> {
    match open(
        Path::new("/etc/alternatives"),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(directory) => dup(&directory)
            .map(Some)
            .map_err(|error| ProcessExecutionError::Io {
                operation: "duplicate system alternatives directory",
                source: io::Error::from_raw_os_error(error.raw_os_error()),
            }),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(ProcessExecutionError::Io {
            operation: "open system alternatives directory",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        }),
    }
}

fn sibling_alias(guest: &str, host: &Path) -> Option<PathBuf> {
    let name = host.file_name()?;
    if guest == SANDBOX_WORKSPACE {
        return Some(Path::new("/workspaces").join(name));
    }
    // Never mask system mounts or make later bubblewrap setup follow a project link.
    if matches!(
        name.to_str()?,
        "bin"
            | "lib"
            | "lib64"
            | "usr"
            | "dev"
            | "proc"
            | "tmp"
            | "etc"
            | "run"
            | "toolchains"
            | "references"
            | "workspace"
            | "workspaces"
            | "git-common"
    ) {
        return None;
    }
    Some(Path::new("/").join(name))
}

fn strong_cwd(
    intent: &ProcessIntent,
    primary_workspace_id: &WorkspaceId,
    cwd_workspace_id: &WorkspaceId,
) -> String {
    match (&intent.cwd, intent.requested_filesystem) {
        (Some(cwd), _) => format!(
            "{}/{}",
            workspace_guest_root(cwd_workspace_id, primary_workspace_id),
            cwd.as_str()
        ),
        (None, ProcessFilesystemScope::None) => "/".to_owned(),
        (None, _) => workspace_guest_root(cwd_workspace_id, primary_workspace_id),
    }
}

fn workspace_guest_root(workspace_id: &WorkspaceId, primary_workspace_id: &WorkspaceId) -> String {
    if workspace_id == primary_workspace_id {
        SANDBOX_WORKSPACE.to_owned()
    } else {
        format!("/workspaces/{}", workspace_id.as_str())
    }
}

fn valid_guest_workspace_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn stdin_policy(stdin: &ProcessStdin) -> Stdio {
    match stdin {
        ProcessStdin::Null => Stdio::null(),
        ProcessStdin::Bytes(_) => Stdio::piped(),
    }
}

// The first bubblewrap status object contains the host PID returned by its namespace clone.
// Only inspect a complete, bounded line from the private bubblewrap status channel.
fn strong_status_child_pid(status: &ForegroundCapture) -> Option<io::Result<Pid>> {
    let capture = status.capture.clone().finish();
    if capture.was_truncated() {
        return Some(Err(io::Error::other("bubblewrap status was truncated")));
    }
    for line in capture.bytes().split_inclusive(|byte| *byte == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        let key = b"\"child-pid\"";
        let Some(start) = line.windows(key.len()).position(|window| window == key) else {
            continue;
        };
        let value = &line[start + key.len()..];
        let parse = || -> Option<Pid> {
            let value = std::str::from_utf8(value).ok()?.trim_start();
            let value = value.strip_prefix(':')?.trim_start();
            let digits = value.bytes().take_while(u8::is_ascii_digit).count();
            let raw = value.get(..digits)?.parse::<i32>().ok()?;
            let remainder = value.get(digits..)?.trim_start();
            if raw <= 1 || !(remainder.starts_with(',') || remainder.starts_with('}')) {
                return None;
            }
            Pid::from_raw(raw)
        };
        return Some(parse().ok_or_else(|| io::Error::other("invalid bubblewrap child-pid")));
    }
    None
}

// A status PID can be recycled after bubblewrap reaps it. Bind the pidfd between two identity
// observations while our unreaped leader is still its parent. Bubblewrap's parent does not create
// another child after reporting this namespace clone.
fn open_strong_namespace(pid: Pid, parent: u32) -> io::Result<OwnedFd> {
    let raw = Pid::as_raw(Some(pid));
    if raw <= 1 || u32::try_from(raw).ok() == Some(parent) {
        return Err(io::Error::other("invalid bubblewrap namespace PID"));
    }
    let before = strong_process_identity(raw)?;
    if before.0 != parent {
        return Err(io::Error::other(
            "bubblewrap namespace PID no longer belongs to its leader",
        ));
    }
    let pidfd = pidfd_open(pid, PidfdFlags::empty())
        .map_err(|error| io::Error::from_raw_os_error(error.raw_os_error()))?;
    let after = strong_process_identity(raw)?;
    if after != before || after.0 != parent {
        return Err(io::Error::other(
            "bubblewrap namespace PID changed while binding its identity",
        ));
    }
    Ok(pidfd)
}

fn strong_process_identity(pid: i32) -> io::Result<(u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let fields = stat
        .rsplit_once(')')
        .map(|(_, fields)| fields)
        .ok_or_else(|| io::Error::other("invalid process stat"))?;
    // After the parenthesized command name, state is field 3, PPid is field 4,
    // and starttime is field 22. The command name itself may contain ')'.
    let mut fields = fields.split_whitespace();
    let parent = fields
        .nth(1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process stat parent PID"))?;
    let starttime = fields
        .nth(17)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process stat starttime"))?;
    Ok((parent, starttime))
}

fn signal_strong_namespace(pidfd: &OwnedFd) -> Result<(), ProcessExecutionError> {
    match pidfd_send_signal(pidfd, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(ProcessExecutionError::Io {
            operation: "terminate Strong PID namespace",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        }),
    }
}

fn wait_for_strong_namespace(
    pidfd: &OwnedFd,
    stopped_at: Instant,
) -> Result<(), ProcessExecutionError> {
    loop {
        let remaining = FOREGROUND_DRAIN_GRACE.saturating_sub(stopped_at.elapsed());
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut descriptors = [PollFd::new(pidfd, PollFlags::IN)];
        match poll(&mut descriptors, Some(&timeout)) {
            Ok(_)
                if descriptors[0]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::NVAL) =>
            {
                return Err(ProcessExecutionError::Io {
                    operation: "confirm Strong PID namespace exit",
                    source: io::Error::other(format!(
                        "pidfd poll reported {:?}",
                        descriptors[0].revents()
                    )),
                });
            }
            Ok(_)
                if descriptors[0]
                    .revents()
                    .intersects(PollFlags::IN | PollFlags::HUP) =>
            {
                return Ok(());
            }
            Ok(0) => {
                return Err(ProcessExecutionError::Io {
                    operation: "confirm Strong PID namespace exit",
                    source: io::Error::new(
                        io::ErrorKind::TimedOut,
                        "namespace exit was not observed within the foreground drain window",
                    ),
                });
            }
            Ok(_) => {
                return Err(ProcessExecutionError::Io {
                    operation: "confirm Strong PID namespace exit",
                    source: io::Error::other("unexpected pidfd poll event"),
                });
            }
            Err(Errno::INTR) => continue,
            Err(error) => {
                return Err(ProcessExecutionError::Io {
                    operation: "confirm Strong PID namespace exit",
                    source: io::Error::from_raw_os_error(error.raw_os_error()),
                });
            }
        }
    }
}

// Own the leader until it has actually been reaped, including on setup and I/O errors.
struct ForegroundChild {
    child: std::process::Child,
    process_group: Pid,
    reaped: bool,
    namespace: ForegroundNamespace,
}

enum ForegroundNamespace {
    AwaitingStatus,
    Held(OwnedFd),
    Unavailable(io::Error),
}

impl ForegroundChild {
    fn bind_namespace(&mut self, status: &ForegroundCapture) {
        if self.reaped || !matches!(self.namespace, ForegroundNamespace::AwaitingStatus) {
            return;
        }
        let Some(pid) = strong_status_child_pid(status) else {
            return;
        };
        self.namespace = match pid.and_then(|pid| open_strong_namespace(pid, self.child.id())) {
            Ok(pidfd) => ForegroundNamespace::Held(pidfd),
            Err(error) => ForegroundNamespace::Unavailable(error),
        };
    }

    fn terminate(&mut self, stopped_at: Instant) -> Result<(), ProcessExecutionError> {
        if let ForegroundNamespace::Held(pidfd) = &self.namespace {
            signal_strong_namespace(pidfd)?;
        }
        terminate_group(&mut self.child, self.process_group)?;
        self.reaped = true;
        if let ForegroundNamespace::Held(pidfd) = &self.namespace {
            wait_for_strong_namespace(pidfd, stopped_at)?;
        }
        Ok(())
    }
}

impl Drop for ForegroundChild {
    fn drop(&mut self) {
        if !self.reaped {
            let stopped_at = Instant::now();
            if let ForegroundNamespace::Held(pidfd) = &self.namespace {
                let _ = signal_strong_namespace(pidfd);
            }
            terminate_group_after_start_failure(&mut self.child);
            if let ForegroundNamespace::Held(pidfd) = &self.namespace {
                let _ = wait_for_strong_namespace(pidfd, stopped_at);
            }
        }
    }
}

struct ForegroundCapture {
    capture: HeadTailCapture,
    end: Option<ProcessCaptureEnd>,
    prefix: Option<&'static [u8]>,
    prefix_offset: usize,
    prefix_matches: bool,
}

impl ForegroundCapture {
    fn new(limit: usize, prefix: Option<&'static [u8]>) -> Self {
        Self {
            capture: HeadTailCapture::new(limit),
            end: None,
            prefix,
            prefix_offset: 0,
            prefix_matches: true,
        }
    }

    fn prefix_status(&self) -> CapturePrefixStatus {
        match self.prefix {
            None => CapturePrefixStatus::NotRequired,
            Some(_) if !self.prefix_matches => CapturePrefixStatus::Mismatch,
            Some(prefix) if self.prefix_offset == prefix.len() => CapturePrefixStatus::Complete,
            Some(_) => CapturePrefixStatus::Incomplete,
        }
    }

    fn push(&mut self, mut bytes: &[u8], on_chunk: impl FnOnce(&[u8])) {
        if let Some(prefix) = self.prefix {
            if self.prefix_offset < prefix.len() {
                let n = (prefix.len() - self.prefix_offset).min(bytes.len());
                self.prefix_matches &=
                    bytes[..n] == prefix[self.prefix_offset..self.prefix_offset + n];
                self.prefix_offset += n;
                bytes = &bytes[n..];
            }
            if !self.prefix_matches || self.prefix_offset < prefix.len() {
                return;
            }
        }
        if !bytes.is_empty() {
            self.capture.push(bytes);
            on_chunk(bytes);
        }
    }
}

enum ForegroundRead {
    Data(usize),
    Eof,
    Pending,
}

fn read_foreground<T: Read>(
    stream: &mut Option<T>,
    capture: &mut ForegroundCapture,
    buffer: &mut [u8],
    operation: &'static str,
    on_chunk: impl FnOnce(&[u8]),
) -> Result<ForegroundRead, ProcessExecutionError> {
    let Some(reader) = stream.as_mut() else {
        return Ok(ForegroundRead::Pending);
    };
    match reader.read(buffer) {
        Ok(0) => {
            *stream = None;
            capture.end = Some(ProcessCaptureEnd::Eof);
            Ok(ForegroundRead::Eof)
        }
        Ok(n) => {
            capture.push(&buffer[..n], on_chunk);
            Ok(ForegroundRead::Data(n))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(ForegroundRead::Pending)
        }
        Err(source) => Err(ProcessExecutionError::Io { operation, source }),
    }
}

// Read only what is immediately available, with a fixed budget even if a detached writer keeps
// producing output. A final one-byte probe also observes EOF after an exactly full budget.
fn drain_foreground_now<T: Read>(
    stream: &mut Option<T>,
    capture: &mut ForegroundCapture,
    operation: &'static str,
    mut on_chunk: impl FnMut(&[u8]),
) -> Result<(), ProcessExecutionError> {
    let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
    let mut remaining = FOREGROUND_FINAL_DRAIN_BYTES;
    while remaining > 0 {
        let size = remaining.min(buffer.len());
        match read_foreground(
            stream,
            capture,
            &mut buffer[..size],
            operation,
            &mut on_chunk,
        )? {
            ForegroundRead::Data(n) => remaining -= n,
            ForegroundRead::Eof | ForegroundRead::Pending => return Ok(()),
        }
    }
    let _ = read_foreground(stream, capture, &mut buffer[..1], operation, on_chunk)?;
    Ok(())
}

// A killed group member can close its pipe after the leader has been reaped. Share the existing
// stop window and final byte budgets across both streams while waiting for an actual EOF.
fn drain_guarded_after_stop<S: Read + AsFd, E: Read + AsFd>(
    stdout: &mut Option<S>,
    stderr: &mut Option<E>,
    stdout_capture: &mut ForegroundCapture,
    stderr_capture: &mut ForegroundCapture,
    stopped_at: Instant,
    output_callback: &ProcessOutputCallback,
) -> Result<(), ProcessExecutionError> {
    // The existing immediate drain permits one extra byte for its final EOF probe.
    let mut stdout_remaining = FOREGROUND_FINAL_DRAIN_BYTES + 1;
    let mut stderr_remaining = FOREGROUND_FINAL_DRAIN_BYTES + 1;
    let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
    let mut first_read = true;
    loop {
        if !first_read && stopped_at.elapsed() >= FOREGROUND_DRAIN_GRACE {
            return Ok(());
        }
        first_read = false;
        let mut progress = false;
        if stdout_remaining > 0 && stdout.is_some() {
            let size = stdout_remaining.min(buffer.len());
            match read_foreground(
                stdout,
                stdout_capture,
                &mut buffer[..size],
                "read structured process stdout",
                |bytes| {
                    output_callback(ProcessOutputChunk {
                        stream: ProcessOutputStream::Stdout,
                        bytes: bytes.to_vec(),
                    });
                },
            )? {
                ForegroundRead::Data(n) => {
                    stdout_remaining -= n;
                    progress = true;
                }
                ForegroundRead::Eof => progress = true,
                ForegroundRead::Pending => {}
            }
        }
        if stderr_remaining > 0 && stderr.is_some() {
            let size = stderr_remaining.min(buffer.len());
            match read_foreground(
                stderr,
                stderr_capture,
                &mut buffer[..size],
                "read structured process stderr",
                |bytes| {
                    output_callback(ProcessOutputChunk {
                        stream: ProcessOutputStream::Stderr,
                        bytes: bytes.to_vec(),
                    });
                },
            )? {
                ForegroundRead::Data(n) => {
                    stderr_remaining -= n;
                    progress = true;
                }
                ForegroundRead::Eof => progress = true,
                ForegroundRead::Pending => {}
            }
        }
        if (stdout.is_none() || stdout_remaining == 0)
            && (stderr.is_none() || stderr_remaining == 0)
        {
            return Ok(());
        }
        let remaining = FOREGROUND_DRAIN_GRACE.saturating_sub(stopped_at.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        if progress {
            continue;
        }
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut descriptors = Vec::with_capacity(2);
        if let Some(stream) = stdout.as_ref()
            && stdout_remaining > 0
        {
            descriptors.push(PollFd::new(stream, PollFlags::IN));
        }
        if let Some(stream) = stderr.as_ref()
            && stderr_remaining > 0
        {
            descriptors.push(PollFd::new(stream, PollFlags::IN));
        }
        match poll(&mut descriptors, Some(&timeout)) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                for descriptor in &descriptors {
                    if descriptor
                        .revents()
                        .intersects(PollFlags::ERR | PollFlags::NVAL)
                    {
                        return Err(ProcessExecutionError::Io {
                            operation: "poll structured process output",
                            source: io::Error::other(format!(
                                "output poll reported {:?}",
                                descriptor.revents()
                            )),
                        });
                    }
                }
            }
            Err(Errno::INTR) => continue,
            Err(error) => {
                return Err(ProcessExecutionError::Io {
                    operation: "poll structured process output",
                    source: io::Error::from_raw_os_error(error.raw_os_error()),
                });
            }
        }
    }
}

fn execute_command(
    command: &mut Command,
    intent: &ProcessIntent,
    cancellation: &ProcessCancellation,
    sandbox_plan: ProcessSandboxPlan,
    inherited_fds: Vec<OwnedFd>,
    status_channel: Option<(UnixStream, UnixStream)>,
    output_callback: ProcessOutputCallback,
) -> Result<ProcessOutput, ProcessExecutionError> {
    let child = command
        .spawn()
        .map_err(|source| match sandbox_plan.requested_level {
            ProcessSandboxLevel::Strong => ProcessExecutionError::StrongSandboxUnavailable,
            ProcessSandboxLevel::Guarded => ProcessExecutionError::Io {
                operation: "spawn structured process",
                source,
            },
        })?;
    drop(inherited_fds);
    let mut child = ForegroundChild {
        process_group: Pid::from_child(&child),
        child,
        reaped: false,
        namespace: ForegroundNamespace::AwaitingStatus,
    };
    let mut stdout = child.child.stdout.take();
    let mut stderr = child.child.stderr.take();
    let mut stdin = child.child.stdin.take();
    let mut status = status_channel.map(|(reader, writer)| {
        drop(writer);
        reader
    });
    set_nonblocking(
        stdout.as_ref().expect("piped process stdout is available"),
        "make structured process stdout nonblocking",
    )?;
    set_nonblocking(
        stderr.as_ref().expect("piped process stderr is available"),
        "make structured process stderr nonblocking",
    )?;
    if let Some(writer) = &stdin {
        set_nonblocking(writer, "make structured process stdin nonblocking")?;
    }
    if let Some(reader) = &status {
        set_nonblocking(reader, "make bubblewrap status channel nonblocking")?;
    }

    let stdin_bytes = match &intent.stdin {
        ProcessStdin::Null => &[][..],
        ProcessStdin::Bytes(bytes) => bytes.as_slice(),
    };
    let mut stdin_offset = 0;
    if stdin_bytes.is_empty() {
        stdin = None;
    }
    let mut stdout_capture = ForegroundCapture::new(
        intent.capture_limit_bytes,
        (sandbox_plan.requested_level == ProcessSandboxLevel::Strong).then_some(STRONG_READY),
    );
    let mut stderr_capture = ForegroundCapture::new(intent.capture_limit_bytes, None);
    let mut status_capture = ForegroundCapture::new(SANDBOX_STATUS_LIMIT, None);
    let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
    let started = Instant::now();
    let mut termination = None;
    let mut drain_started = None;
    let mut forced_stop_at = None;
    let (termination, capture_end) = loop {
        let interruption = if cancellation.is_cancelled() {
            Some((ProcessTermination::Cancelled, ProcessCaptureEnd::Cancelled))
        } else if started.elapsed() >= intent.timeout {
            Some((
                ProcessTermination::TimedOut,
                ProcessCaptureEnd::ExecutionDeadline,
            ))
        } else {
            None
        };
        if let Some((interrupted, capture_end)) = interruption {
            if !child.reaped {
                if sandbox_plan.requested_level == ProcessSandboxLevel::Strong {
                    drain_foreground_now(
                        &mut status,
                        &mut status_capture,
                        "read bubblewrap status channel",
                        |_| {},
                    )?;
                    child.bind_namespace(&status_capture);
                }
                let stopped_at = Instant::now();
                child.terminate(stopped_at)?;
                forced_stop_at = Some(stopped_at);
                stdin = None;
            }
            break (termination.unwrap_or(interrupted), capture_end);
        }
        if termination.is_none()
            && let Some(status) =
                child
                    .child
                    .try_wait()
                    .map_err(|source| ProcessExecutionError::Io {
                        operation: "poll structured process",
                        source,
                    })?
        {
            child.reaped = true;
            stdin = None;
            signal_group(child.process_group)?;
            termination = Some(ProcessTermination::Exited {
                code: status.code(),
            });
            drain_started = Some(Instant::now());
        }
        if let Some(exited) = termination {
            if stdout.is_none() && stderr.is_none() && status.is_none() {
                break (exited, ProcessCaptureEnd::Eof);
            }
            if drain_started
                .expect("exit starts the shared drain deadline")
                .elapsed()
                >= FOREGROUND_DRAIN_GRACE
            {
                break (exited, ProcessCaptureEnd::DrainDeadline);
            }
        }

        let mut progress = false;
        let read = read_foreground(
            &mut stdout,
            &mut stdout_capture,
            &mut buffer,
            "read structured process stdout",
            |bytes| {
                output_callback(ProcessOutputChunk {
                    stream: ProcessOutputStream::Stdout,
                    bytes: bytes.to_vec(),
                })
            },
        )?;
        progress |= !matches!(read, ForegroundRead::Pending);
        let read = read_foreground(
            &mut stderr,
            &mut stderr_capture,
            &mut buffer,
            "read structured process stderr",
            |bytes| {
                output_callback(ProcessOutputChunk {
                    stream: ProcessOutputStream::Stderr,
                    bytes: bytes.to_vec(),
                })
            },
        )?;
        progress |= !matches!(read, ForegroundRead::Pending);
        let read = read_foreground(
            &mut status,
            &mut status_capture,
            &mut buffer,
            "read bubblewrap status channel",
            |_| {},
        )?;
        progress |= !matches!(read, ForegroundRead::Pending);
        if sandbox_plan.requested_level == ProcessSandboxLevel::Strong {
            child.bind_namespace(&status_capture);
        }
        if let Some(writer) = &mut stdin {
            let end = (stdin_offset + SESSION_IO_CHUNK_BYTES).min(stdin_bytes.len());
            match writer.write(&stdin_bytes[stdin_offset..end]) {
                Ok(0) => {
                    return Err(ProcessExecutionError::Io {
                        operation: "write structured process stdin",
                        source: io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write process stdin",
                        ),
                    });
                }
                Ok(n) => {
                    stdin_offset += n;
                    progress = true;
                    if stdin_offset == stdin_bytes.len() {
                        stdin = None;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => stdin = None,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(source) => {
                    return Err(ProcessExecutionError::Io {
                        operation: "write structured process stdin",
                        source,
                    });
                }
            }
        }
        if !progress {
            let mut pause =
                SUPERVISION_INTERVAL.min(intent.timeout.saturating_sub(started.elapsed()));
            if let Some(drain_started) = drain_started {
                pause = pause.min(FOREGROUND_DRAIN_GRACE.saturating_sub(drain_started.elapsed()));
            }
            thread::sleep(pause);
        }
    };
    drop(stdin);
    if sandbox_plan.requested_level == ProcessSandboxLevel::Guarded
        && let Some(stopped_at) = forced_stop_at
    {
        drain_guarded_after_stop(
            &mut stdout,
            &mut stderr,
            &mut stdout_capture,
            &mut stderr_capture,
            stopped_at,
            &output_callback,
        )?;
    } else {
        drain_foreground_now(
            &mut stdout,
            &mut stdout_capture,
            "read structured process stdout",
            |bytes| {
                output_callback(ProcessOutputChunk {
                    stream: ProcessOutputStream::Stdout,
                    bytes: bytes.to_vec(),
                });
            },
        )?;
    }
    if sandbox_plan.requested_level == ProcessSandboxLevel::Strong
        && let Some(stopped_at) = forced_stop_at
    {
        // Reaping bubblewrap can precede closure of the namespace's output descriptors.
        // Give an incomplete readiness prefix a short proof window after forced termination;
        // an observed normal exit has already used its own drain window and never enters here.
        while stdout_capture.prefix_status() == CapturePrefixStatus::Incomplete
            && stdout_capture.end.is_none()
            && stopped_at.elapsed() < FOREGROUND_DRAIN_GRACE
        {
            let read = read_foreground(
                &mut stdout,
                &mut stdout_capture,
                &mut buffer,
                "read structured process stdout",
                |bytes| {
                    output_callback(ProcessOutputChunk {
                        stream: ProcessOutputStream::Stdout,
                        bytes: bytes.to_vec(),
                    });
                },
            )?;
            if stdout_capture.prefix_status() != CapturePrefixStatus::Incomplete
                || stdout_capture.end.is_some()
            {
                break;
            }
            let mut progress = !matches!(read, ForegroundRead::Pending);
            let read = read_foreground(
                &mut stderr,
                &mut stderr_capture,
                &mut buffer,
                "read structured process stderr",
                |bytes| {
                    output_callback(ProcessOutputChunk {
                        stream: ProcessOutputStream::Stderr,
                        bytes: bytes.to_vec(),
                    });
                },
            )?;
            progress |= !matches!(read, ForegroundRead::Pending);
            let read = read_foreground(
                &mut status,
                &mut status_capture,
                &mut buffer,
                "read bubblewrap status channel",
                |_| {},
            )?;
            progress |= !matches!(read, ForegroundRead::Pending);
            if !progress {
                thread::sleep(
                    SUPERVISION_INTERVAL
                        .min(FOREGROUND_DRAIN_GRACE.saturating_sub(stopped_at.elapsed())),
                );
            }
        }
    }
    if sandbox_plan.requested_level != ProcessSandboxLevel::Guarded || forced_stop_at.is_none() {
        drain_foreground_now(
            &mut stderr,
            &mut stderr_capture,
            "read structured process stderr",
            |bytes| {
                output_callback(ProcessOutputChunk {
                    stream: ProcessOutputStream::Stderr,
                    bytes: bytes.to_vec(),
                });
            },
        )?;
    }
    drain_foreground_now(
        &mut status,
        &mut status_capture,
        "read bubblewrap status channel",
        |_| {},
    )?;
    let strong_ready = stdout_capture.prefix_status();
    let stdout_capture_end = stdout_capture.end.unwrap_or(capture_end);
    let stderr_capture_end = stderr_capture.end.unwrap_or(capture_end);
    if sandbox_plan.requested_level == ProcessSandboxLevel::Strong {
        if matches!(termination, ProcessTermination::Cancelled)
            && strong_ready == CapturePrefixStatus::Incomplete
            && stdout_capture_end == ProcessCaptureEnd::Eof
        {
            return Err(ProcessExecutionError::CancelledBeforeStart);
        }
        if strong_ready == CapturePrefixStatus::Incomplete
            && stdout_capture_end != ProcessCaptureEnd::Eof
        {
            // A bounded collection can stop before the entire readiness prefix is read.
            // Without EOF the command may already have started, so this is not a proven
            // pre-start cancellation or a known Strong setup failure.
            return Err(ProcessExecutionError::Io {
                operation: "verify Strong process readiness",
                source: io::Error::other(
                    "readiness prefix is incomplete without stdout EOF; command start is unknown",
                ),
            });
        }
        if !strong_setup_proven(&status_capture.capture.finish())
            || strong_ready != CapturePrefixStatus::Complete
        {
            return Err(ProcessExecutionError::StrongSandboxUnavailable);
        }
        if forced_stop_at.is_some() {
            let namespace =
                std::mem::replace(&mut child.namespace, ForegroundNamespace::AwaitingStatus);
            match namespace {
                ForegroundNamespace::Held(_) => {}
                ForegroundNamespace::Unavailable(source) => {
                    return Err(ProcessExecutionError::Io {
                        operation: "bind Strong PID namespace identity",
                        source,
                    });
                }
                ForegroundNamespace::AwaitingStatus => {
                    return Err(ProcessExecutionError::Io {
                        operation: "confirm Strong PID namespace exit",
                        source: io::Error::other(
                            "namespace identity was not available before termination",
                        ),
                    });
                }
            }
        }
    }
    Ok(ProcessOutput {
        sandbox_plan,
        termination,
        stdout: stdout_capture.capture.finish(),
        stderr: stderr_capture.capture.finish(),
        stdout_capture_end,
        stderr_capture_end,
        elapsed: started.elapsed(),
    })
}

fn strong_setup_proven(status: &CapturedProcessStream) -> bool {
    let bytes = status.bytes();
    !status.was_truncated()
        && [
            b"\"child-pid\"".as_slice(),
            b"\"mnt-namespace\"".as_slice(),
            b"\"net-namespace\"".as_slice(),
            b"\"pid-namespace\"".as_slice(),
        ]
        .into_iter()
        .all(|required| {
            bytes
                .windows(required.len())
                .any(|window| window == required)
        })
}

fn terminate_group(
    child: &mut std::process::Child,
    process_group: Pid,
) -> Result<(), ProcessExecutionError> {
    signal_group(process_group)?;
    // A Strong command may have started a descendant in a separate session;
    // the supervisor must still ensure the bwrap leader dies so the kernel
    // tears down its private PID namespace.
    let _ = child.kill();
    child.wait().map_err(|source| ProcessExecutionError::Io {
        operation: "reap terminated process group leader",
        source,
    })?;
    Ok(())
}

fn signal_group(process_group: Pid) -> Result<(), ProcessExecutionError> {
    match kill_process_group(process_group, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(ProcessExecutionError::Io {
            operation: "terminate structured process group",
            source: io::Error::from_raw_os_error(error.raw_os_error()),
        }),
    }
}

fn terminate_group_after_start_failure(child: &mut std::process::Child) {
    let process_group = Pid::from_child(child);
    let _ = signal_group(process_group);
    let _ = child.kill();
    let _ = child.wait();
}

fn background_readiness_timeout(runtime_timeout: Duration) -> Duration {
    if runtime_timeout.is_zero() {
        BACKGROUND_READINESS_TIMEOUT
    } else {
        runtime_timeout.min(BACKGROUND_READINESS_TIMEOUT)
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "This readiness boundary keeps child, proof channels, deadline, capture, and both cancellation sources explicit through spawn supervision."
)]
fn await_background_strong_ready(
    child: &mut std::process::Child,
    stdout: &mut dyn ReadAsFd,
    mut stderr: Option<&mut dyn ReadAsFd>,
    status_reader: &mut UnixStream,
    runtime_timeout: Duration,
    initial_stdout: &mut HeadTailCapture,
    initial_stderr: &mut HeadTailCapture,
    started: Instant,
    cancellation: &ProcessCancellation,
    external_cancellation: &ProcessCancellation,
    ready_marker: &'static [u8],
    keep_output_nonblocking: bool,
    preview: Option<&ProcessPreviewCapability>,
) -> Result<Option<ProcessTermination>, ProcessExecutionError> {
    for result in [
        set_nonblocking(
            &*status_reader,
            "make background Strong status channel nonblocking",
        ),
        set_nonblocking(&*stdout, "make background Strong stdout nonblocking"),
    ] {
        if let Err(error) = result {
            terminate_group_after_start_failure(child);
            return Err(error);
        }
    }
    if let Some(stderr) = stderr.as_deref_mut()
        && let Err(error) = set_nonblocking(&*stderr, "make background Strong stderr nonblocking")
    {
        terminate_group_after_start_failure(child);
        return Err(error);
    }
    let mut status_capture = HeadTailCapture::new(SANDBOX_STATUS_LIMIT);
    let mut status_done = false;
    let mut prefix_offset = 0usize;
    let mut prefix_matches = true;
    let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
    let readiness_timeout = background_readiness_timeout(runtime_timeout);
    let result = loop {
        if cancellation.is_cancelled() || external_cancellation.is_cancelled() {
            break Err(ProcessExecutionError::CancelledBeforeStart);
        }
        if started.elapsed() >= readiness_timeout {
            break Err(ProcessExecutionError::SessionTerminated(
                ProcessTermination::TimedOut,
            ));
        }
        // For a plain launch, sample exit before reading the proof channels.
        // If the command exits between polls, its final writes are available
        // on the poll that observes the exit.
        let exit_before_read = if preview.is_none() {
            child.try_wait()
        } else {
            Ok(None)
        };
        if !status_done {
            match status_reader.read(&mut buffer) {
                Ok(0) => status_done = true,
                Ok(amount) => {
                    status_capture.push(&buffer[..amount]);
                    status_done = buffer[..amount].contains(&b'\n');
                    if status_capture.total_bytes > SANDBOX_STATUS_LIMIT {
                        break Err(ProcessExecutionError::StrongSandboxUnavailable);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(source) => {
                    break Err(ProcessExecutionError::Io {
                        operation: "read background Strong status channel",
                        source,
                    });
                }
            }
        }
        let stdout_closed = match stdout.read(&mut buffer) {
            Ok(0) => true,
            Ok(amount) => {
                let mut bytes = &buffer[..amount];
                if prefix_offset < ready_marker.len() {
                    let prefix_bytes = (ready_marker.len() - prefix_offset).min(bytes.len());
                    prefix_matches &= bytes[..prefix_bytes]
                        == ready_marker[prefix_offset..prefix_offset + prefix_bytes];
                    prefix_offset += prefix_bytes;
                    bytes = &bytes[prefix_bytes..];
                }
                if !prefix_matches {
                    break Err(ProcessExecutionError::StrongSandboxUnavailable);
                }
                if prefix_offset == ready_marker.len() && !bytes.is_empty() {
                    initial_stdout.push(bytes);
                }
                false
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
            Err(source) => {
                break Err(ProcessExecutionError::Io {
                    operation: "read background Strong readiness",
                    source,
                });
            }
        };
        if let Some(stderr) = stderr.as_deref_mut()
            && let Err(error) = drain_nonblocking_stream(
                stderr,
                initial_stderr,
                "read background Strong stderr during readiness",
            )
        {
            break Err(error);
        }
        let strong_proven = status_done && strong_setup_proven(&status_capture.clone().finish());
        let entry_proven = strong_proven && prefix_offset == ready_marker.len();
        let exit = if preview.is_some() {
            child.try_wait()
        } else {
            exit_before_read
        };
        let exit = match exit {
            Ok(status) => status,
            Err(source) => {
                break Err(ProcessExecutionError::Io {
                    operation: "poll background Strong process readiness",
                    source,
                });
            }
        };
        if entry_proven && preview.is_none() {
            break exit
                .map(|status| finish_background_exit(Pid::from_child(child), status))
                .transpose();
        }
        if let Some(status) = exit {
            if strong_proven {
                let exit_detail = status.code().map_or_else(
                    || "terminated without an exit code".to_owned(),
                    |code| format!("exited with status {code}"),
                );
                break Err(ProcessExecutionError::BackgroundStartupFailed {
                    detail: format!("background process exited before readiness ({exit_detail})"),
                });
            }
            break Err(ProcessExecutionError::StrongSandboxUnavailable);
        }
        if stdout_closed && (preview.is_some() || prefix_offset < ready_marker.len() || status_done)
        {
            if strong_proven {
                break Err(ProcessExecutionError::BackgroundStartupFailed {
                    detail: "background process stdout closed before readiness was confirmed"
                        .to_owned(),
                });
            }
            break Err(ProcessExecutionError::StrongSandboxUnavailable);
        }
        // A preview also needs a live application on its fixed owner channel.
        if entry_proven && preview.is_some_and(preview_application_is_ready) {
            break Ok(None);
        }
        thread::sleep(
            SUPERVISION_INTERVAL.min(readiness_timeout.saturating_sub(started.elapsed())),
        );
    };
    if result.is_err() {
        terminate_group_after_start_failure(child);
        return result;
    }
    // Pipe readers use blocking reads in the monitor; the PTY master stays
    // nonblocking because its duplicated input handle shares file status flags.
    // If restoring flags fails, the child has already been spawned but no
    // handle can be returned to the owner; terminate and reap before reporting
    // the startup failure so the caller can retain an honest unknown outcome.
    if !keep_output_nonblocking
        && let Err(error) =
            clear_nonblocking(stdout, "restore background Strong stdout blocking mode")
    {
        terminate_group_after_start_failure(child);
        return Err(error);
    }
    if let Some(stderr) = stderr
        && let Err(error) =
            clear_nonblocking(stderr, "restore background Strong stderr blocking mode")
    {
        terminate_group_after_start_failure(child);
        return Err(error);
    }
    if let Err(error) = clear_nonblocking(status_reader, "restore background Strong status mode") {
        terminate_group_after_start_failure(child);
        return Err(error);
    }
    result
}

fn preview_application_is_ready(preview: &ProcessPreviewCapability) -> bool {
    if preview.role != PreviewRole::Application {
        return false;
    }
    let socket_path = preview.runtime_host_path.join("channel.sock");
    let Ok(mut socket) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(20)));
    let _ = socket.set_write_timeout(Some(Duration::from_millis(20)));
    if socket.write_all(&[0]).is_err() {
        return false;
    }
    let mut status = [0_u8; 1];
    socket.read_exact(&mut status).is_ok() && status[0] == 1
}

fn drain_nonblocking_stream(
    stream: &mut (impl Read + ?Sized),
    capture: &mut HeadTailCapture,
    operation: &'static str,
) -> Result<(), ProcessExecutionError> {
    let mut buffer = [0_u8; SESSION_IO_CHUNK_BYTES];
    let mut drained = 0;
    // Bound each readiness turn so a noisy child cannot starve namespace and
    // preview probes while its diagnostics are retained in a bounded capture.
    while drained < SESSION_IO_CHUNK_BYTES * 8 {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(amount) => {
                capture.push(&buffer[..amount]);
                drained += amount;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(source) => return Err(ProcessExecutionError::Io { operation, source }),
        }
    }
    Ok(())
}

fn clear_nonblocking<T: AsFd + ?Sized>(
    fd: &T,
    operation: &'static str,
) -> Result<(), ProcessExecutionError> {
    let flags = fcntl_getfl(fd).map_err(|error| ProcessExecutionError::Io {
        operation,
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })?;
    fcntl_setfl(fd, flags & !OFlags::NONBLOCK).map_err(|error| ProcessExecutionError::Io {
        operation,
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    })
}

/// Entry point used only by the CodePursuit binary's fixed private re-exec role.
/// The proxy destination and UDS location remain constants in this module.
pub fn run_preview_process_role(role: &str, port: u16, argv: &[String]) -> Result<i32, String> {
    let port = std::num::NonZeroU16::new(port).ok_or("preview port must be nonzero")?;
    if argv.first().is_none_or(String::is_empty) {
        return Err("preview role requires the real child command after `--`".to_owned());
    }
    match role {
        "app" => run_preview_application_role(port.get(), argv),
        "mcp" => run_preview_mcp_role(port.get(), argv),
        _ => Err("unknown private preview role".to_owned()),
    }
}

const PREVIEW_GUEST_SOCKET: &str = "/run/codepursuit-preview/channel.sock";
const PREVIEW_PROBE_BYTE: u8 = 0;

fn run_preview_application_role(port: u16, argv: &[String]) -> Result<i32, String> {
    let listener = UnixListener::bind(PREVIEW_GUEST_SOCKET)
        .map_err(|error| format!("bind private preview socket: {error}"))?;
    let _socket_cleanup = RemovePreviewSocket;
    std::fs::set_permissions(PREVIEW_GUEST_SOCKET, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("protect private preview socket: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("configure private preview socket: {error}"))?;
    let stopped = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let relay_stop = Arc::clone(&stopped);
    let relay_failed = Arc::clone(&failed);
    let relay = thread::spawn(move || {
        if let Err(error) = accept_application_relay(listener, port, relay_stop) {
            relay_failed.store(true, Ordering::Release);
            Err(error)
        } else {
            Ok(())
        }
    });
    run_preview_child(argv, stopped, failed, relay)
}

struct RemovePreviewSocket;

impl Drop for RemovePreviewSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(PREVIEW_GUEST_SOCKET);
    }
}

fn run_preview_mcp_role(port: u16, argv: &[String]) -> Result<i32, String> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("bind preview loopback port {port}: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("configure preview loopback port {port}: {error}"))?;
    let stopped = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let relay_stop = Arc::clone(&stopped);
    let relay_failed = Arc::clone(&failed);
    let relay = thread::spawn(move || {
        if let Err(error) = accept_mcp_relay(listener, relay_stop) {
            relay_failed.store(true, Ordering::Release);
            Err(error)
        } else {
            Ok(())
        }
    });
    run_preview_child(argv, stopped, failed, relay)
}

fn run_preview_child(
    argv: &[String],
    stopped: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    relay: thread::JoinHandle<io::Result<()>>,
) -> Result<i32, String> {
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            stopped.store(true, Ordering::Release);
            let _ = relay.join();
            return Err(format!("start preview child command: {error}"));
        }
    };
    let status = loop {
        if failed.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            stopped.store(true, Ordering::Release);
            let _ = relay.join();
            return Err("private preview relay stopped unexpectedly".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(SUPERVISION_INTERVAL),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                stopped.store(true, Ordering::Release);
                let _ = relay.join();
                return Err(format!("wait for preview child command: {error}"));
            }
        }
    };
    stopped.store(true, Ordering::Release);
    relay
        .join()
        .map_err(|_| "private preview relay thread panicked".to_owned())?
        .map_err(|error| format!("private preview relay failed: {error}"))?;
    Ok(status.code().unwrap_or(1))
}

fn accept_application_relay(
    listener: UnixListener,
    port: u16,
    stopped: Arc<AtomicBool>,
) -> io::Result<()> {
    while !stopped.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                thread::spawn(move || relay_application_connection(stream, port));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(SUPERVISION_INTERVAL);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn relay_application_connection(mut unix: UnixStream, port: u16) {
    let mut first = [0_u8; 1];
    if unix.read_exact(&mut first).is_err() {
        return;
    }
    if first[0] == PREVIEW_PROBE_BYTE {
        let ready = TcpStream::connect_timeout(
            &std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)),
            Duration::from_millis(200),
        )
        .is_ok();
        let _ = unix.write_all(&[u8::from(ready)]);
        let _ = unix.shutdown(Shutdown::Both);
        return;
    }
    let Ok(mut tcp) = TcpStream::connect_timeout(
        &std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)),
        Duration::from_secs(2),
    ) else {
        return;
    };
    if tcp.write_all(&first).is_err() {
        return;
    }
    copy_unix_tcp(&mut unix, &mut tcp);
}

fn accept_mcp_relay(listener: TcpListener, stopped: Arc<AtomicBool>) -> io::Result<()> {
    accept_mcp_relay_at(listener, PathBuf::from(PREVIEW_GUEST_SOCKET), stopped)
}

fn accept_mcp_relay_at(
    listener: TcpListener,
    socket_path: PathBuf,
    stopped: Arc<AtomicBool>,
) -> io::Result<()> {
    while !stopped.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let socket_path = socket_path.clone();
                thread::spawn(move || relay_mcp_connection_at(stream, &socket_path));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(SUPERVISION_INTERVAL);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn relay_mcp_connection_at(mut tcp: TcpStream, socket_path: &Path) {
    let Ok(mut unix) = UnixStream::connect(socket_path) else {
        return;
    };
    copy_tcp_unix(&mut tcp, &mut unix);
}

fn copy_unix_tcp(unix: &mut UnixStream, tcp: &mut TcpStream) {
    let (Ok(mut unix_reader), Ok(mut tcp_writer)) = (unix.try_clone(), tcp.try_clone()) else {
        return;
    };
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut unix_reader, &mut tcp_writer);
        let _ = tcp_writer.shutdown(Shutdown::Write);
    });
    let _ = io::copy(tcp, unix);
    let _ = unix.shutdown(Shutdown::Write);
    let _ = upload.join();
}

fn copy_tcp_unix(tcp: &mut TcpStream, unix: &mut UnixStream) {
    let (Ok(mut tcp_reader), Ok(mut unix_writer)) = (tcp.try_clone(), unix.try_clone()) else {
        return;
    };
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut tcp_reader, &mut unix_writer);
        let _ = unix_writer.shutdown(Shutdown::Write);
    });
    let _ = io::copy(unix, tcp);
    let _ = tcp.shutdown(Shutdown::Write);
    let _ = upload.join();
}

fn finish_background_exit(
    process_group: Pid,
    status: ExitStatus,
) -> Result<ProcessTermination, ProcessExecutionError> {
    signal_group(process_group)?;
    Ok(ProcessTermination::Exited {
        code: status.code(),
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "The monitor owns separate child, group, stream, status, deadline, capture, and cancellation resources until reap."
)]
fn monitor_background_process_with_output(
    child: std::process::Child,
    process_group: Pid,
    observed_exit: Option<ProcessTermination>,
    output_reader: BackgroundOutputReader,
    status_reader: UnixStream,
    timeout: Duration,
    capture_limit: usize,
    started: Instant,
    inner: Arc<BackgroundProcessInner>,
    external_cancellation: ProcessCancellation,
    initial_stdout: HeadTailCapture,
    initial_stderr: HeadTailCapture,
    on_terminal: Option<BackgroundProcessTerminalObserver>,
) -> Result<ProcessOutput, ProcessExecutionError> {
    let result = monitor_background_process_inner(
        child,
        process_group,
        observed_exit,
        output_reader,
        status_reader,
        timeout,
        capture_limit,
        started,
        Arc::clone(&inner),
        external_cancellation,
        initial_stdout,
        initial_stderr,
        on_terminal,
    );
    if result.is_err() {
        inner
            .state
            .lock()
            .expect("background process state lock poisoned")
            .complete = true;
    }
    result
}

#[allow(
    clippy::too_many_arguments,
    reason = "The monitor owns separate child, group, stream and status handles plus independent deadline, capture, readiness and cancellation facts until reap."
)]
fn monitor_background_process_inner(
    mut child: std::process::Child,
    process_group: Pid,
    observed_exit: Option<ProcessTermination>,
    output_reader: BackgroundOutputReader,
    status_reader: UnixStream,
    timeout: Duration,
    capture_limit: usize,
    started: Instant,
    inner: Arc<BackgroundProcessInner>,
    external_cancellation: ProcessCancellation,
    initial_stdout: HeadTailCapture,
    initial_stderr: HeadTailCapture,
    on_terminal: Option<BackgroundProcessTerminalObserver>,
) -> Result<ProcessOutput, ProcessExecutionError> {
    let (stdout_worker, stderr_worker) = match output_reader {
        BackgroundOutputReader::Pipes { stdout, stderr } => {
            let stdout_state = Arc::clone(&inner);
            let stdout_worker = thread::spawn(move || {
                capture_stream(stdout, capture_limit, None, |bytes| {
                    stdout_state
                        .state
                        .lock()
                        .expect("background process state lock poisoned")
                        .stdout
                        .push(bytes);
                })
            });
            let stderr_state = Arc::clone(&inner);
            let stderr_worker = thread::spawn(move || {
                capture_stream(stderr, capture_limit, None, |bytes| {
                    stderr_state
                        .state
                        .lock()
                        .expect("background process state lock poisoned")
                        .stderr
                        .push(bytes);
                })
            });
            (stdout_worker, Some(stderr_worker))
        }
        BackgroundOutputReader::Terminal(terminal) => {
            let stdout_state = Arc::clone(&inner);
            let stdout_worker = thread::spawn(move || {
                capture_stream(
                    TerminalMasterReader {
                        file: terminal,
                        block_on_empty: true,
                    },
                    capture_limit,
                    None,
                    |bytes| {
                        stdout_state
                            .state
                            .lock()
                            .expect("background process state lock poisoned")
                            .stdout
                            .push(bytes);
                    },
                )
            });
            (stdout_worker, None)
        }
    };
    // Keep servicing bubblewrap's status descriptor for the whole supervised
    // lifetime. Closing it after readiness can make bubblewrap lose its final
    // child status write and surface a deliberate nonzero exit as signal None.
    let status_worker =
        thread::spawn(move || capture_stream(status_reader, SANDBOX_STATUS_LIMIT, None, |_| {}));
    let termination = match observed_exit {
        Some(exit) => exit,
        None => loop {
            if inner.cancellation.is_cancelled() || external_cancellation.is_cancelled() {
                terminate_group(&mut child, process_group)?;
                break ProcessTermination::Cancelled;
            }
            let elapsed = started.elapsed();
            if !timeout.is_zero() && elapsed >= timeout {
                terminate_group(&mut child, process_group)?;
                break ProcessTermination::TimedOut;
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|source| ProcessExecutionError::Io {
                    operation: "poll background process",
                    source,
                })?
            {
                break finish_background_exit(process_group, status)?;
            }
            let sleep = if timeout.is_zero() {
                SUPERVISION_INTERVAL
            } else {
                SUPERVISION_INTERVAL.min(timeout.saturating_sub(elapsed))
            };
            thread::sleep(sleep);
        },
    };
    let (stdout, _) = join_capture(stdout_worker)?;
    let (stderr, _) = stderr_worker
        .map(join_capture)
        .transpose()?
        .unwrap_or_else(|| {
            (
                HeadTailCapture::new(capture_limit).finish(),
                CapturePrefixStatus::NotRequired,
            )
        });
    let _status = join_capture(status_worker)?;
    // Take the shared state snapshot before constructing the output.  Holding
    // a MutexGuard across the `stdout` expression below would make its second
    // state lock reentrant and deadlock the supervisor during every terminal
    // process.  The supervisor owns this thread through reap, so a deadlock
    // here would also make stop() wait forever.
    let sandbox_plan = {
        let state = inner
            .state
            .lock()
            .expect("background process state lock poisoned");
        state.sandbox_plan.clone()
    };
    let output = ProcessOutput {
        sandbox_plan,
        termination,
        stdout: merge_captures(initial_stdout.finish(), stdout, capture_limit),
        stderr: merge_captures(initial_stderr.finish(), stderr, capture_limit),
        stdout_capture_end: ProcessCaptureEnd::Eof,
        stderr_capture_end: ProcessCaptureEnd::Eof,
        elapsed: started.elapsed(),
    };
    if let Some(on_terminal) = on_terminal {
        on_terminal(&output);
    }
    {
        let mut state = inner
            .state
            .lock()
            .expect("background process state lock poisoned");
        state.termination = Some(termination);
        state.stdout = capture_from_stream(&output.stdout);
        state.stderr = capture_from_stream(&output.stderr);
        state.complete = true;
    }
    Ok(output)
}

fn capture_from_stream(stream: &CapturedProcessStream) -> HeadTailCapture {
    let head = stream.head_bytes().to_vec();
    let tail = stream.tail_bytes().to_vec();
    HeadTailCapture {
        head_limit: head.len(),
        tail_limit: tail.len(),
        total_bytes: stream.bytes().len().saturating_add(stream.omitted_bytes()),
        head,
        tail: tail.into_iter().collect(),
    }
}

fn merge_captures(
    initial: CapturedProcessStream,
    rest: CapturedProcessStream,
    limit: usize,
) -> CapturedProcessStream {
    if initial.bytes().is_empty() {
        return rest;
    }
    let initial_omitted = initial.omitted_bytes();
    let rest_omitted = rest.omitted_bytes();
    let mut capture = HeadTailCapture::new(limit);
    capture.total_bytes = initial_omitted;
    capture.push(initial.bytes());
    capture.push(rest.bytes());
    capture.total_bytes = capture.total_bytes.saturating_add(rest_omitted);
    let merged = capture.finish();
    // The readiness token is intentionally excluded from model-visible output;
    // only bytes emitted after the proof belong to the task stream.
    merged
}

/// Bounded head/tail retention shared by process output and Workspace discovery.
#[derive(Clone)]
pub struct HeadTailCapture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_limit: usize,
    tail_limit: usize,
    total_bytes: usize,
}

impl HeadTailCapture {
    pub fn new(limit: usize) -> Self {
        let tail_limit = limit / 2;
        Self {
            head: Vec::with_capacity(limit.saturating_sub(tail_limit).min(8192)),
            tail: VecDeque::with_capacity(tail_limit.min(8192)),
            head_limit: limit - tail_limit,
            tail_limit,
            total_bytes: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.total_bytes += bytes.len();
        let head_bytes = self
            .head_limit
            .saturating_sub(self.head.len())
            .min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_bytes]);
        if self.tail_limit == 0 {
            return;
        }
        self.tail.extend(&bytes[head_bytes..]);
        let excess = self.tail.len().saturating_sub(self.tail_limit);
        self.tail.drain(..excess);
    }

    pub fn finish(mut self) -> CapturedProcessStream {
        let head_len = self.head.len();
        let retained_bytes = head_len + self.tail.len();
        self.head.extend(self.tail);
        CapturedProcessStream {
            bytes: self.head,
            head_len,
            omitted_bytes: self.total_bytes - retained_bytes,
        }
    }
}

fn capture_stream(
    mut stream: impl Read,
    limit: usize,
    required_prefix: Option<&'static [u8]>,
    mut on_chunk: impl FnMut(&[u8]),
) -> io::Result<(CapturedProcessStream, CapturePrefixStatus)> {
    let mut capture = HeadTailCapture::new(limit);
    let mut prefix_offset = 0;
    let mut prefix_matches = true;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let mut bytes = &buffer[..read];
        if let Some(prefix) = required_prefix {
            if prefix_offset < prefix.len() {
                let prefix_bytes = (prefix.len() - prefix_offset).min(bytes.len());
                prefix_matches &=
                    bytes[..prefix_bytes] == prefix[prefix_offset..prefix_offset + prefix_bytes];
                prefix_offset += prefix_bytes;
                bytes = &bytes[prefix_bytes..];
            }
            if !prefix_matches || prefix_offset < prefix.len() {
                continue;
            }
        }
        if !bytes.is_empty() {
            capture.push(bytes);
            on_chunk(bytes);
        }
    }
    let prefix_status = match required_prefix {
        None => CapturePrefixStatus::NotRequired,
        Some(_) if !prefix_matches => CapturePrefixStatus::Mismatch,
        Some(prefix) if prefix_offset == prefix.len() => CapturePrefixStatus::Complete,
        Some(_) => CapturePrefixStatus::Incomplete,
    };
    Ok((capture.finish(), prefix_status))
}

fn join_capture<T>(worker: thread::JoinHandle<io::Result<T>>) -> Result<T, ProcessExecutionError> {
    worker
        .join()
        .map_err(|_| ProcessExecutionError::IoWorkerPanicked)?
        .map_err(|source| ProcessExecutionError::Io {
            operation: "capture structured process output",
            source,
        })
}

#[cfg(test)]
mod session_read_tests {
    use super::*;
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    use std::sync::mpsc::channel;

    #[test]
    fn stdout_written_between_empty_read_and_exit_poll() {
        let intent = ProcessIntent {
            intent_digest: IntentDigest::new("process-session-exit-test".to_owned()).unwrap(),
            argv: vec!["/bin/sh".to_owned()],
            cwd: None,
            environment: BTreeMap::new(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: 1024,
            timeout: Duration::from_secs(10),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
        };
        let json_line = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        let line_and_next = format!("{json_line}next\n");
        let cases = [
            (
                "line complete",
                line_and_next.as_str(),
                None,
                false,
                false,
                false,
            ),
            ("exact complete", "body", Some(4), false, false, false),
            ("line partial", "abc", None, true, false, false),
            ("exact partial", "abc", Some(4), true, false, false),
            ("partial with stdout open", "abc", None, true, false, true),
            ("cancel after exit", json_line, None, false, true, false),
        ];
        let mut failures = Vec::new();

        for (name, output, exact, partial, cancel_after_exit, keep_stdout_open) in cases {
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    "IFS= read -r gate; printf '%s' \"$1\"",
                    "session-read-test",
                    output,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0);
            let cancellation = ProcessCancellation::default();
            let mut session = spawn_process_session(
                &mut command,
                Vec::new(),
                None,
                &intent,
                &cancellation,
                false,
            )
            .unwrap();
            let mut child_stdin = session.stdin.take().unwrap();
            let child_pid = session.process_group;
            let child_id = session.child.as_ref().unwrap().id();
            let (arrived, wait_for_empty) = channel();
            let (resume, wait_for_exit) = channel();
            let (read_done, wait_for_read) = channel();
            session.empty_stdout_gate = Some((arrived, wait_for_exit));
            let controller_cancellation = cancellation.clone();
            let controller = thread::spawn(move || {
                wait_for_empty.recv().unwrap();
                // Keep a real pipe writer open so the next empty read is WouldBlock, not EOF.
                let stdout_writer = keep_stdout_open.then(|| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(format!("/proc/{child_id}/fd/1"))
                        .unwrap()
                });
                child_stdin.write_all(b"go\n").unwrap();
                // Leave the real exit waitable for observe_termination's try_wait.
                assert!(
                    waitid(
                        WaitId::Pid(child_pid),
                        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
                    )
                    .unwrap()
                    .is_some()
                );
                if cancel_after_exit {
                    controller_cancellation.cancel();
                }
                resume.send(()).unwrap();
                if stdout_writer.is_some() {
                    wait_for_read.recv().unwrap();
                }
            });

            let result = match exact {
                Some(length) => session.read_exact(length, Duration::from_secs(10), &cancellation),
                None => session.read_line(1024, Duration::from_secs(10), &cancellation),
            };
            if keep_stdout_open {
                read_done.send(()).unwrap();
            }
            // If reading failed before reaching the gate, release the controller too.
            let reached_gate = session.empty_stdout_gate.take().is_none();
            controller.join().unwrap();
            let matched =
                match &result {
                    Ok(bytes) if name == "line complete" => bytes == json_line.as_bytes(),
                    Ok(bytes) if name == "exact complete" => bytes == b"body",
                    Err(ProcessExecutionError::SessionTerminated(ProcessTermination::Exited {
                        code: Some(0),
                    })) if partial => session.read_buffer == b"abc",
                    Err(ProcessExecutionError::SessionTerminated(
                        ProcessTermination::Cancelled,
                    )) if cancel_after_exit => true,
                    _ => false,
                };
            eprintln!("{name}: {result:?}; buffered {:?}", session.read_buffer);
            if !reached_gate || !matched {
                failures.push(format!(
                    "{name}: {result:?}, buffered {:?}",
                    session.read_buffer
                ));
            }

            if name == "line complete" && matched {
                let timed_out = session.read_line(1024, Duration::ZERO, &cancellation);
                let cancelled = ProcessCancellation::default();
                cancelled.cancel();
                let cancelled_read = session.read_line(1024, Duration::from_secs(1), &cancelled);
                let next = session.read_line(1024, Duration::from_secs(1), &cancellation);
                if !matches!(
                    timed_out,
                    Err(ProcessExecutionError::SessionTerminated(
                        ProcessTermination::TimedOut
                    ))
                ) || !matches!(
                    cancelled_read,
                    Err(ProcessExecutionError::SessionTerminated(
                        ProcessTermination::Cancelled
                    ))
                ) || !matches!(&next, Ok(bytes) if bytes == b"next\n")
                {
                    failures.push(format!(
                        "buffered deadline/cancellation: {timed_out:?}, {cancelled_read:?}, {next:?}"
                    ));
                }
            }
            session.close().unwrap();
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

#[cfg(test)]
mod preview_relay_tests {
    use super::*;
    use rustix::io::fcntl_getfd;

    #[test]
    fn guarded_forced_drain_observes_delayed_eof_on_both_streams() {
        struct ClosePeerOnPending {
            reader: UnixStream,
            peer: Option<UnixStream>,
            saw_pending: Arc<AtomicBool>,
        }

        impl Read for ClosePeerOnPending {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let result = self.reader.read(buffer);
                if result
                    .as_ref()
                    .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                {
                    self.saw_pending.store(true, Ordering::Release);
                    drop(self.peer.take());
                }
                result
            }
        }

        impl AsFd for ClosePeerOnPending {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.reader.as_fd()
            }
        }

        let make_reader = || {
            let (reader, peer) = UnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            let saw_pending = Arc::new(AtomicBool::new(false));
            (
                ClosePeerOnPending {
                    reader,
                    peer: Some(peer),
                    saw_pending: Arc::clone(&saw_pending),
                },
                saw_pending,
            )
        };
        let (stdout_reader, stdout_pending) = make_reader();
        let (stderr_reader, stderr_pending) = make_reader();
        let mut stdout = Some(stdout_reader);
        let mut stderr = Some(stderr_reader);
        let mut stdout_capture = ForegroundCapture::new(64, None);
        let mut stderr_capture = ForegroundCapture::new(64, None);
        let callback: ProcessOutputCallback = Arc::new(|_| {});

        drain_guarded_after_stop(
            &mut stdout,
            &mut stderr,
            &mut stdout_capture,
            &mut stderr_capture,
            Instant::now(),
            &callback,
        )
        .unwrap();

        assert!(stdout_pending.load(Ordering::Acquire));
        assert!(stderr_pending.load(Ordering::Acquire));
        assert_eq!(stdout_capture.end, Some(ProcessCaptureEnd::Eof));
        assert_eq!(stderr_capture.end, Some(ProcessCaptureEnd::Eof));
    }

    #[test]
    fn guarded_forced_drain_shares_finite_byte_budgets() {
        struct ContinuousOutput {
            fd: UnixStream,
            stream: ProcessOutputStream,
            order: Arc<Mutex<Vec<ProcessOutputStream>>>,
            reads: usize,
            returned_pending: bool,
        }

        impl Read for ContinuousOutput {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if self.reads == 2 && !self.returned_pending {
                    self.returned_pending = true;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.reads += 1;
                self.order.lock().unwrap().push(self.stream);
                buffer.fill(b'x');
                Ok(buffer.len())
            }
        }

        impl AsFd for ContinuousOutput {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.fd.as_fd()
            }
        }

        let (stdout_fd, mut stdout_peer) = UnixStream::pair().unwrap();
        let (stderr_fd, mut stderr_peer) = UnixStream::pair().unwrap();
        // Make the descriptors readable when both controlled readers return Pending.
        stdout_peer.write_all(b"x").unwrap();
        stderr_peer.write_all(b"x").unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut stdout = Some(ContinuousOutput {
            fd: stdout_fd,
            stream: ProcessOutputStream::Stdout,
            order: Arc::clone(&order),
            reads: 0,
            returned_pending: false,
        });
        let mut stderr = Some(ContinuousOutput {
            fd: stderr_fd,
            stream: ProcessOutputStream::Stderr,
            order: Arc::clone(&order),
            reads: 0,
            returned_pending: false,
        });
        let mut stdout_capture = ForegroundCapture::new(64, None);
        let mut stderr_capture = ForegroundCapture::new(64, None);
        let callback: ProcessOutputCallback = Arc::new(|_| {});

        drain_guarded_after_stop(
            &mut stdout,
            &mut stderr,
            &mut stdout_capture,
            &mut stderr_capture,
            Instant::now(),
            &callback,
        )
        .unwrap();

        let limit = FOREGROUND_FINAL_DRAIN_BYTES + 1;
        assert_eq!(stdout_capture.capture.total_bytes, limit);
        assert_eq!(stderr_capture.capture.total_bytes, limit);
        assert_eq!(stdout_capture.end, None);
        assert_eq!(stderr_capture.end, None);
        assert!(stdout.as_ref().unwrap().returned_pending);
        assert!(stderr.as_ref().unwrap().returned_pending);
        let order = order.lock().unwrap();
        assert_eq!(order.len(), 18);
        for pair in order.chunks_exact(2) {
            assert_eq!(
                pair,
                [ProcessOutputStream::Stdout, ProcessOutputStream::Stderr]
            );
        }
    }

    #[test]
    fn guarded_forced_drain_leaves_open_streams_unfinished_at_deadline() {
        struct ReadOne(UnixStream);

        impl Read for ReadOne {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0.read(&mut buffer[..1])
            }
        }

        impl AsFd for ReadOne {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.0.as_fd()
            }
        }

        let (stdout_reader, mut stdout_peer) = UnixStream::pair().unwrap();
        let (stderr_reader, mut stderr_peer) = UnixStream::pair().unwrap();
        stdout_reader.set_nonblocking(true).unwrap();
        stderr_reader.set_nonblocking(true).unwrap();
        stdout_peer.write_all(b"xy").unwrap();
        stderr_peer.write_all(b"xy").unwrap();
        let mut stdout = Some(ReadOne(stdout_reader));
        let mut stderr = Some(ReadOne(stderr_reader));
        let mut stdout_capture = ForegroundCapture::new(64, None);
        let mut stderr_capture = ForegroundCapture::new(64, None);
        let callback: ProcessOutputCallback = Arc::new(|_| {});
        let stopped_at = Instant::now().checked_sub(FOREGROUND_DRAIN_GRACE).unwrap();

        drain_guarded_after_stop(
            &mut stdout,
            &mut stderr,
            &mut stdout_capture,
            &mut stderr_capture,
            stopped_at,
            &callback,
        )
        .unwrap();

        assert!(stdout.is_some());
        assert!(stderr.is_some());
        assert_eq!(stdout_capture.end, None);
        assert_eq!(stderr_capture.end, None);
        assert_eq!(stdout_capture.capture.total_bytes, 1);
        assert_eq!(stderr_capture.capture.total_bytes, 1);
    }

    #[test]
    fn strong_cancel_with_unfinished_ready_prefix_is_unproven() {
        strong_cancel_before_ready_case(false, false);
    }

    #[test]
    fn strong_cancel_waits_for_delayed_stdout_eof_after_reap() {
        strong_cancel_before_ready_case(true, false);
    }

    #[test]
    fn strong_cancel_with_complete_ready_prefix_does_not_wait() {
        strong_cancel_before_ready_case(false, true);
    }

    fn strong_cancel_before_ready_case(delayed_eof: bool, complete_prefix: bool) {
        const CASE_ENV: &str = "CODEPURSUIT_B08_UNPROVEN_READY";
        if std::env::var_os(CASE_ENV).is_none() {
            let test_name = if complete_prefix {
                "process::preview_relay_tests::strong_cancel_with_complete_ready_prefix_does_not_wait"
            } else if delayed_eof {
                "process::preview_relay_tests::strong_cancel_waits_for_delayed_stdout_eof_after_reap"
            } else {
                "process::preview_relay_tests::strong_cancel_with_unfinished_ready_prefix_is_unproven"
            };
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_name, "--nocapture"])
                .env(CASE_ENV, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        use rustix::process::{WaitOptions, kill_process, set_child_subreaper, waitpid};
        set_child_subreaper(Pid::from_raw(1)).unwrap();
        struct DescendantCleanup(PathBuf);
        impl Drop for DescendantCleanup {
            fn drop(&mut self) {
                if let Ok(value) = std::fs::read_to_string(self.0.join("pid"))
                    && let Ok(raw) = value.parse()
                    && let Some(pid) = Pid::from_raw(raw)
                {
                    let _ = kill_process(pid, Signal::KILL);
                    let _ = waitpid(Some(pid), WaitOptions::empty());
                }
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory =
            std::env::temp_dir().join(format!("codepursuit-b08-unproven-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let _cleanup = DescendantCleanup(directory.clone());
        let (status_reader, status_writer) = UnixStream::pair().unwrap();
        fcntl_setfd(&status_writer, FdFlags::empty()).unwrap();
        let script = if delayed_eof {
            // Only the leader owns the lifetime pipe's writer. Its death releases the
            // descendant's read; stdout/status then remain open for another 50 ms.
            r#"import os,subprocess,sys,time
read_fd,write_fd=os.pipe()
child='import os,sys,time; os.read(int(sys.argv[1]),1); time.sleep(0.05)'
p=subprocess.Popen([sys.executable,'-c',child,str(read_fd)], start_new_session=True,
                   stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                   pass_fds=(read_fd,int(sys.argv[2])))
os.close(read_fd)
open(sys.argv[1], 'w').write(str(p.pid))
os.write(2,b'wrapper-started')
time.sleep(1.5)
"#
        } else {
            r#"import os,subprocess,sys,time
p=subprocess.Popen(['/bin/sleep','1.2'], start_new_session=True, stdin=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, pass_fds=(int(sys.argv[2]),))
open(sys.argv[1], 'w').write(str(p.pid))
if sys.argv[3] == 'ready':
    status=('{"child-pid":%d,"mnt-namespace":2,"net-namespace":3,"pid-namespace":4}\n' % p.pid).encode()
    os.write(int(sys.argv[2]),status)
    os.write(1,b'CODEPURSUIT_STRONG_READY_V1\n')
os.write(2,b'wrapper-started')
time.sleep(1.5)
"#
        };
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-c", script])
            .arg(directory.join("pid"))
            .arg(status_writer.as_raw_fd().to_string())
            .arg(if complete_prefix {
                "ready"
            } else {
                "incomplete"
            })
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let intent = ProcessIntent {
            intent_digest: IntentDigest::new("strong-unproven-ready-test").unwrap(),
            argv: vec!["/bin/sleep".to_owned(), "1".to_owned()],
            cwd: None,
            environment: BTreeMap::new(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: 4096,
            timeout: Duration::from_secs(2),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
        };
        let sandbox_plan = ProcessSandboxPlan {
            intent_digest: intent.intent_digest.clone(),
            requested_level: ProcessSandboxLevel::Strong,
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
            max_open_files: Some(STRONG_NOFILE_LIMIT),
        };
        let cancellation = ProcessCancellation::default();
        let callback_cancellation = cancellation.clone();
        let cancelled_at = Arc::new(Mutex::new(None));
        let callback_cancelled_at = Arc::clone(&cancelled_at);
        let started = Instant::now();
        let result = execute_command(
            &mut command,
            &intent,
            &cancellation,
            sandbox_plan,
            Vec::new(),
            Some((status_reader, status_writer)),
            Arc::new(move |chunk| {
                if chunk.stream == ProcessOutputStream::Stderr {
                    *callback_cancelled_at.lock().unwrap() = Some(Instant::now());
                    callback_cancellation.cancel();
                }
            }),
        );
        let elapsed = started.elapsed();
        let after_cancel = cancelled_at.lock().unwrap().unwrap().elapsed();
        eprintln!(
            "Strong cancellation delayed_eof={delayed_eof}, complete_prefix={complete_prefix}: total={elapsed:?}, after_cancel={after_cancel:?}, {result:?}"
        );
        assert!(elapsed < Duration::from_millis(700));
        if complete_prefix {
            let output = result.expect("complete readiness and status proof preserve cancellation");
            assert_eq!(output.termination(), ProcessTermination::Cancelled);
            assert_eq!(output.stdout_capture_end(), ProcessCaptureEnd::Eof);
            assert!(output.stdout().bytes().is_empty());
            let raw = std::fs::read_to_string(directory.join("pid"))
                .unwrap()
                .parse()
                .unwrap();
            let pid = Pid::from_raw(raw).unwrap();
            let pidfd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
            let mut descriptors = [PollFd::new(&pidfd, PollFlags::IN)];
            let no_wait = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert!(
                poll(&mut descriptors, Some(&no_wait)).unwrap() > 0
                    && !descriptors[0]
                        .revents()
                        .intersects(PollFlags::ERR | PollFlags::NVAL)
                    && descriptors[0]
                        .revents()
                        .intersects(PollFlags::IN | PollFlags::HUP),
                "the reported child must have exited before cancellation returns"
            );
            assert!(after_cancel < Duration::from_millis(150));
        } else if delayed_eof {
            assert!(
                matches!(result, Err(ProcessExecutionError::CancelledBeforeStart)),
                "stdout EOF after reap must prove cancellation before start, got {result:?}"
            );
        } else {
            assert!(
                matches!(result,
                    Err(ProcessExecutionError::Io { operation: "verify Strong process readiness", ref source })
                    if source.to_string().contains("command start is unknown")
                ),
                "expected an unproven start, got {result:?}"
            );
        }
    }

    #[test]
    fn strong_process_cancel_before_ready_is_cancelled_after_reaping() {
        let (status_reader, status_writer) = UnixStream::pair().unwrap();
        fcntl_setfd(&status_writer, FdFlags::empty()).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf 'wrapper-started\\n' >&2; while :; do /bin/sleep 1; done",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let intent = ProcessIntent {
            intent_digest: IntentDigest::new("strong-cancel-before-ready-test").unwrap(),
            argv: vec!["/bin/sleep".to_owned(), "10".to_owned()],
            cwd: None,
            environment: BTreeMap::new(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: 4096,
            timeout: Duration::from_secs(3),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
        };
        let sandbox_plan = ProcessSandboxPlan {
            intent_digest: intent.intent_digest.clone(),
            requested_level: ProcessSandboxLevel::Strong,
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
            max_open_files: Some(STRONG_NOFILE_LIMIT),
        };
        let cancellation = ProcessCancellation::default();
        let worker_cancellation = cancellation.clone();
        let (started_sender, started_receiver) = std::sync::mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let output_callback: ProcessOutputCallback = Arc::new(move |chunk| {
                if chunk.stream == ProcessOutputStream::Stderr && !chunk.bytes.is_empty() {
                    let _ = started_sender.send(());
                }
            });
            execute_command(
                &mut command,
                &intent,
                &worker_cancellation,
                sandbox_plan,
                Vec::new(),
                Some((status_reader, status_writer)),
                output_callback,
            )
        });

        let wrapper_started = started_receiver
            .recv_timeout(Duration::from_secs(1))
            .is_ok();
        cancellation.cancel();
        let result = worker.join().unwrap();
        assert!(
            wrapper_started,
            "test process did not reach its startup handshake"
        );
        assert!(
            matches!(result, Err(ProcessExecutionError::CancelledBeforeStart)),
            "expected cancellation before Strong readiness, got {result:?}"
        );
    }

    #[test]
    fn background_readiness_remains_bounded_for_no_deadline_runtime() {
        assert_eq!(
            background_readiness_timeout(Duration::ZERO),
            BACKGROUND_READINESS_TIMEOUT
        );
        assert_eq!(
            background_readiness_timeout(Duration::from_millis(25)),
            Duration::from_millis(25)
        );
        assert_eq!(
            background_readiness_timeout(Duration::from_secs(86_400)),
            BACKGROUND_READINESS_TIMEOUT
        );
    }

    #[test]
    fn terminal_master_and_slave_duplicates_are_close_on_exec() {
        let master =
            openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = ioctl_tiocgptpeer(
            &master,
            OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
        )
        .unwrap();
        let descriptors = [
            duplicate_cloexec(&master, "test duplicate PTY master").unwrap(),
            duplicate_cloexec(&slave, "test duplicate PTY stdin").unwrap(),
            duplicate_cloexec(&slave, "test duplicate PTY stdout").unwrap(),
            duplicate_cloexec(&slave, "test duplicate PTY stderr").unwrap(),
        ];
        for descriptor in descriptors {
            assert!(
                fcntl_getfd(&descriptor).unwrap().contains(FdFlags::CLOEXEC),
                "duplicated PTY descriptor {} must be close-on-exec",
                descriptor.as_raw_fd(),
            );
        }
    }

    #[test]
    fn helper_mount_descriptor_survives_exec_for_bubblewrap() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-preview-helper-fd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let runtime = File::open(&directory).unwrap();
        let capability =
            ProcessPreviewCapability::background_application(4173, runtime, directory.clone())
                .unwrap();
        let mounts = duplicate_preview_mounts(&capability).unwrap();
        let flags = rustix::io::fcntl_getfd(&mounts.helper_binary).unwrap();
        assert!(
            !flags.contains(FdFlags::CLOEXEC),
            "bubblewrap must inherit the anchored helper descriptor for --ro-bind-fd"
        );
        drop(mounts);
        drop(capability);
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn readiness_of_an_exited_background_command_requires_both_proofs() {
        let namespaces =
            b"{\"child-pid\":1,\"mnt-namespace\":1,\"net-namespace\":1,\"pid-namespace\":1}\n";
        for (status_bytes, stdout_bytes, proven) in [
            (
                namespaces.as_slice(),
                "CODEPURSUIT_STRONG_READY_V1\nout",
                true,
            ),
            (namespaces.as_slice(), "CODEPURSUIT_STRONG_READY_", false),
            (
                b"{}\n".as_slice(),
                "CODEPURSUIT_STRONG_READY_V1\nout",
                false,
            ),
        ] {
            let mut child = Command::new("/bin/sh")
                .args([
                    "-c",
                    "printf '%s' \"$1\"; printf err >&2; exit 7",
                    "check",
                    stdout_bytes,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let (mut status_reader, mut status_writer) = UnixStream::pair().unwrap();
            status_writer.write_all(status_bytes).unwrap();
            drop(status_writer);
            // Keep both pipes unread until the real child has exited.
            assert_eq!(child.wait().unwrap().code(), Some(7));
            let mut initial_stdout = HeadTailCapture::new(64);
            let mut initial_stderr = HeadTailCapture::new(64);
            let result = await_background_strong_ready(
                &mut child,
                &mut stdout,
                Some(&mut stderr),
                &mut status_reader,
                Duration::from_secs(3),
                &mut initial_stdout,
                &mut initial_stderr,
                Instant::now(),
                &ProcessCancellation::default(),
                &ProcessCancellation::default(),
                STRONG_READY,
                false,
                None,
            );
            if proven {
                assert_eq!(
                    result.unwrap(),
                    Some(ProcessTermination::Exited { code: Some(7) })
                );
                assert_eq!(initial_stdout.finish().bytes(), b"out");
                assert_eq!(initial_stderr.finish().bytes(), b"err");
            } else {
                assert!(matches!(
                    result,
                    Err(ProcessExecutionError::BackgroundStartupFailed { .. }
                        | ProcessExecutionError::StrongSandboxUnavailable)
                ));
            }
        }
    }

    #[test]
    fn readiness_observed_exit_survives_monitor_cancellation_and_deadline() {
        // Leave everything after the real entry marker queued for the monitor.
        struct EntryReader<'a>(&'a mut std::process::ChildStdout);
        impl AsFd for EntryReader<'_> {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.0.as_fd()
            }
        }
        impl Read for EntryReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let len = buf.len().min(STRONG_READY.len());
                self.0.read(&mut buf[..len])
            }
        }
        let exited = ProcessTermination::Exited { code: Some(0) };
        for (exit_before_readiness, cancel, expected) in [
            (true, true, exited),
            (true, false, exited),
            (false, true, ProcessTermination::Cancelled),
            (false, false, ProcessTermination::TimedOut),
        ] {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "printf 'CODEPURSUIT_STRONG_READY_V1\\ntail'; printf err >&2; read -r release; exit 0"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            let process_group = Pid::from_child(&child);
            let mut stdout = child.stdout.take().unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let mut gate = child.stdin.take();
            if exit_before_readiness {
                drop(gate.take());
                assert_eq!(child.wait().unwrap().code(), Some(0));
            }
            let (mut status_reader, mut status_writer) = UnixStream::pair().unwrap();
            status_writer.write_all(b"{\"child-pid\":1,\"mnt-namespace\":1,\"net-namespace\":1,\"pid-namespace\":1}\n").unwrap();
            drop(status_writer);
            let cancellation = ProcessCancellation::default();
            let mut initial_stdout = HeadTailCapture::new(64);
            let mut initial_stderr = HeadTailCapture::new(64);
            let timeout = Duration::from_secs(3);
            let started = Instant::now();
            let observed_exit = await_background_strong_ready(
                &mut child,
                &mut EntryReader(&mut stdout),
                Some(&mut stderr),
                &mut status_reader,
                timeout,
                &mut initial_stdout,
                &mut initial_stderr,
                started,
                &cancellation,
                &ProcessCancellation::default(),
                STRONG_READY,
                false,
                None,
            )
            .unwrap();
            assert_eq!(observed_exit, exit_before_readiness.then_some(exited));
            assert_eq!(initial_stdout.total_bytes, 0);
            let inner = readiness_test_monitor(
                IntentDigest::new("readiness-exit").unwrap(),
                &initial_stdout,
                &initial_stderr,
                &cancellation,
            );
            // Supply the monitor with a cancellation or an already elapsed budget.
            let monitor_start = if cancel {
                cancellation.cancel();
                started
            } else {
                started - timeout
            };
            let callback_inner = Arc::clone(&inner);
            let (callback_sender, callback_receiver) = std::sync::mpsc::channel();
            let output = monitor_background_process_with_output(
                child,
                process_group,
                observed_exit,
                BackgroundOutputReader::Pipes { stdout, stderr },
                status_reader,
                timeout,
                64,
                monitor_start,
                inner,
                ProcessCancellation::default(),
                initial_stdout,
                initial_stderr,
                Some(Box::new(move |output| {
                    let state = callback_inner
                        .state
                        .try_lock()
                        .expect("terminal callback must run outside the state lock");
                    assert!(!state.complete);
                    assert_eq!(state.termination, None);
                    drop(state);
                    callback_sender.send(output.clone()).unwrap();
                })),
            )
            .unwrap();
            drop(gate);
            assert_eq!(output.termination(), expected);
            assert_eq!(callback_receiver.try_recv().unwrap(), output);
            if exit_before_readiness {
                assert_eq!(output.stdout().bytes(), b"tail");
                assert_eq!(output.stderr().bytes(), b"err");
            }
        }
    }

    #[test]
    fn background_monitor_error_does_not_invoke_terminal_callback() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "printf output; exit 7"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let process_group = Pid::from_child(&child);
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let exit = ProcessTermination::Exited {
            code: child.wait().unwrap().code(),
        };
        let (status_reader, status_writer) = UnixStream::pair().unwrap();
        status_reader.set_nonblocking(true).unwrap();
        let initial_stdout = HeadTailCapture::new(64);
        let initial_stderr = HeadTailCapture::new(64);
        let cancellation = ProcessCancellation::default();
        let inner = readiness_test_monitor(
            IntentDigest::new("monitor-error").unwrap(),
            &initial_stdout,
            &initial_stderr,
            &cancellation,
        );
        let callback_called = Arc::new(AtomicBool::new(false));
        let worker_callback_called = Arc::clone(&callback_called);
        let result = monitor_background_process_with_output(
            child,
            process_group,
            Some(exit),
            BackgroundOutputReader::Pipes { stdout, stderr },
            status_reader,
            Duration::from_secs(3),
            64,
            Instant::now(),
            Arc::clone(&inner),
            ProcessCancellation::default(),
            initial_stdout,
            initial_stderr,
            Some(Box::new(move |_| {
                worker_callback_called.store(true, Ordering::SeqCst);
            })),
        );
        drop(status_writer);
        assert!(matches!(
            result,
            Err(ProcessExecutionError::Io {
                operation: "capture structured process output",
                source,
            }) if source.kind() == io::ErrorKind::WouldBlock
        ));
        assert!(!callback_called.load(Ordering::SeqCst));
        let state = inner.state.lock().unwrap();
        assert!(state.complete);
        assert_eq!(state.termination, None);
    }

    #[test]
    fn readiness_reprobes_quiet_preview_and_drains_startup_stderr() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-preview-readiness-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let preview = ProcessPreviewCapability::background_application(
            4173,
            File::open(&directory).unwrap(),
            directory.clone(),
        )
        .unwrap();
        let socket_path = directory.join("channel.sock");
        let stderr_complete_path = directory.join("stderr-complete");
        let listener_stderr_complete_path = stderr_complete_path.clone();
        let listener_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !listener_stderr_complete_path.exists() {
                assert!(
                    Instant::now() < deadline,
                    "child must finish the startup stderr write before preview readiness"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let listener = UnixListener::bind(socket_path).unwrap();
            for ready in [false, true] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut probe = [0_u8; 1];
                stream.read_exact(&mut probe).unwrap();
                assert_eq!(probe, [PREVIEW_PROBE_BYTE]);
                stream.write_all(&[u8::from(ready)]).unwrap();
            }
        });
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "printf 'CODEPURSUIT_STRONG_READY_V1\\n'; head -c 131072 /dev/zero >&2 && : > \"$CODEPURSUIT_TEST_STDERR_COMPLETE\" && sleep 2",
            ])
            .env("CODEPURSUIT_TEST_STDERR_COMPLETE", &stderr_complete_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (mut status_reader, mut status_writer) = UnixStream::pair().unwrap();
        status_writer
            .write_all(
                b"{\"child-pid\":1,\"mnt-namespace\":1,\"net-namespace\":1,\"pid-namespace\":1}\n",
            )
            .unwrap();
        let intent = ProcessIntent {
            intent_digest: IntentDigest::new("preview-readiness-test").unwrap(),
            argv: vec!["/bin/sh".to_owned()],
            cwd: None,
            environment: BTreeMap::new(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: 4096,
            timeout: Duration::from_secs(3),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
        };
        let cancellation = ProcessCancellation::default();
        let mut initial_stdout = HeadTailCapture::new(4096);
        let mut initial_stderr = HeadTailCapture::new(4096);
        let started = Instant::now();

        let observed_exit = await_background_strong_ready(
            &mut child,
            &mut stdout,
            Some(&mut stderr),
            &mut status_reader,
            intent.timeout,
            &mut initial_stdout,
            &mut initial_stderr,
            started,
            &cancellation,
            &ProcessCancellation::default(),
            STRONG_READY,
            false,
            Some(&preview),
        )
        .unwrap();

        assert_eq!(initial_stdout.total_bytes, 0);
        assert!(
            initial_stderr.total_bytes > 64 * 1024,
            "readiness must drain diagnostics beyond a pipe buffer"
        );
        listener_thread.join().unwrap();
        drop(status_writer);
        let process_group = Pid::from_child(&child);
        let inner = readiness_test_monitor(
            intent.intent_digest.clone(),
            &initial_stdout,
            &initial_stderr,
            &cancellation,
        );
        let output = monitor_background_process_with_output(
            child,
            process_group,
            observed_exit,
            BackgroundOutputReader::Pipes { stdout, stderr },
            status_reader,
            intent.timeout,
            intent.capture_limit_bytes,
            started,
            inner,
            ProcessCancellation::default(),
            initial_stdout,
            initial_stderr,
            None,
        )
        .unwrap();
        assert_eq!(
            output.stderr().bytes().len() + output.stderr().omitted_bytes(),
            131072,
            "startup bytes remain part of the final task output"
        );
        drop(preview);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn readiness_test_monitor(
        intent_digest: IntentDigest,
        stdout: &HeadTailCapture,
        stderr: &HeadTailCapture,
        cancellation: &ProcessCancellation,
    ) -> Arc<BackgroundProcessInner> {
        Arc::new(BackgroundProcessInner {
            state: Mutex::new(BackgroundProcessState {
                sandbox_plan: ProcessSandboxPlan {
                    intent_digest,
                    requested_level: ProcessSandboxLevel::Strong,
                    requested_network: ProcessNetworkPolicy::Denied,
                    requested_filesystem: ProcessFilesystemScope::None,
                    max_open_files: Some(STRONG_NOFILE_LIMIT),
                },
                stdout: stdout.clone(),
                stderr: stderr.clone(),
                termination: None,
                complete: false,
                terminal: false,
            }),
            cancellation: cancellation.clone(),
            terminal_stdin: None,
        })
    }

    #[test]
    fn background_terminal_resize_rejects_hung_up_slave_before_completion() {
        let master =
            openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = ioctl_tiocgptpeer(
            &master,
            OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
        )
        .unwrap();
        let cancellation = ProcessCancellation::default();
        let capture = HeadTailCapture::new(1024);
        let mut inner = readiness_test_monitor(
            IntentDigest::new("sha256:terminal-resize-hangup".to_owned()).unwrap(),
            &capture,
            &capture,
            &cancellation,
        );
        let state = Arc::get_mut(&mut inner).unwrap();
        state.terminal_stdin = Some(Mutex::new(File::from(master)));
        state.state.get_mut().unwrap().terminal = true;
        let process = BackgroundProcessHandle {
            inner,
            join: Mutex::new(BackgroundProcessJoin {
                worker: None,
                result: None,
            }),
            join_ready: Condvar::new(),
        };
        drop(slave);

        assert!(!process.is_complete());
        assert!(matches!(
            process.resize_terminal(40, 120, &cancellation),
            Err(ProcessExecutionError::SessionClosed)
        ));
    }

    #[test]
    fn readiness_reports_stdout_eof_before_child_exit_and_reaps_process() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-preview-readiness-eof-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let preview = ProcessPreviewCapability::background_application(
            4173,
            File::open(&directory).unwrap(),
            directory.clone(),
        )
        .unwrap();
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "printf 'CODEPURSUIT_STRONG_READY_V1\\n'; exec 1>&-; sleep 30",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (mut status_reader, mut status_writer) = UnixStream::pair().unwrap();
        status_writer
            .write_all(
                b"{\"child-pid\":1,\"mnt-namespace\":1,\"net-namespace\":1,\"pid-namespace\":1}\n",
            )
            .unwrap();
        let cancellation = ProcessCancellation::default();
        let mut initial_stdout = HeadTailCapture::new(4096);
        let mut initial_stderr = HeadTailCapture::new(4096);

        let error = await_background_strong_ready(
            &mut child,
            &mut stdout,
            Some(&mut stderr),
            &mut status_reader,
            Duration::from_secs(3),
            &mut initial_stdout,
            &mut initial_stderr,
            Instant::now(),
            &cancellation,
            &ProcessCancellation::default(),
            STRONG_READY,
            false,
            Some(&preview),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            ProcessExecutionError::BackgroundStartupFailed { ref detail }
                if detail.contains("stdout closed before readiness was confirmed")
        ));
        assert!(
            child.try_wait().unwrap().is_some(),
            "failed startup is reaped"
        );
        drop(status_writer);
        drop(preview);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn process_write_error_reports_bytes_accepted_before_child_exit() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-process-write-progress-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let workspace = ManagedWorkspace::open(
            &directory,
            codepursuit_protocol::WorkspaceId::new("write-progress-workspace").unwrap(),
        )
        .unwrap();
        let intent = ProcessIntent {
            intent_digest: IntentDigest::new("write-progress-test").unwrap(),
            argv: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "/usr/bin/head -c 1 >/dev/null; /bin/sleep 0.1".to_owned(),
            ],
            cwd: None,
            environment: workspace.process_environment(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: 4096,
            timeout: Duration::from_secs(2),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
        };
        let cancellation = ProcessCancellation::default();
        let mut process = workspace
            .start_process_session(&intent, ProcessSandboxLevel::Guarded, &cancellation)
            .unwrap();

        let error = process
            .write_with_progress(
                &vec![b'x'; MAX_PROCESS_STDIN_BYTES],
                Duration::from_secs(2),
                &cancellation,
            )
            .unwrap_err();

        assert!(error.bytes_written() > 0);
        process.close().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_socket_bridges_http_and_websocket_bytes_between_fixed_local_listeners() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-preview-relay-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let socket_path = directory.join("channel.sock");
        let app = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let app_port = app.local_addr().unwrap().port();
        let app_server = thread::spawn(move || {
            drop(app.accept().unwrap()); // readiness probe
            let (mut stream, _) = app.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            assert!(request.starts_with(b"GET /preview HTTP/1.1\r\n"));
            assert!(request.ends_with(b"\x81\x05hello"));
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n\x81\x05world")
                .unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
        });

        let unix_listener = UnixListener::bind(&socket_path).unwrap();
        unix_listener.set_nonblocking(true).unwrap();
        let app_stop = Arc::new(AtomicBool::new(false));
        let app_loop_stop = Arc::clone(&app_stop);
        let app_relay = thread::spawn(move || {
            accept_application_relay(unix_listener, app_port, app_loop_stop).unwrap();
        });

        let browser_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let browser_address = browser_listener.local_addr().unwrap();
        browser_listener.set_nonblocking(true).unwrap();
        let browser_stop = Arc::new(AtomicBool::new(false));
        let browser_loop_stop = Arc::clone(&browser_stop);
        let browser_socket_path = socket_path.clone();
        let browser_relay = thread::spawn(move || {
            accept_mcp_relay_at(browser_listener, browser_socket_path, browser_loop_stop).unwrap();
        });

        let mut probe = UnixStream::connect(&socket_path).unwrap();
        probe.write_all(&[PREVIEW_PROBE_BYTE]).unwrap();
        let mut ready = [0_u8; 1];
        probe.read_exact(&mut ready).unwrap();
        assert_eq!(ready, [1]);

        let mut browser = TcpStream::connect(browser_address).unwrap();
        browser
            .write_all(b"GET /preview HTTP/1.1\r\nUpgrade: websocket\r\n\r\n\x81\x05hello")
            .unwrap();
        browser.shutdown(Shutdown::Write).unwrap();
        let mut response = Vec::new();
        browser.read_to_end(&mut response).unwrap();
        assert_eq!(
            response,
            b"HTTP/1.1 101 Switching Protocols\r\n\r\n\x81\x05world"
        );
        app_server.join().unwrap();
        app_stop.store(true, Ordering::Release);
        browser_stop.store(true, Ordering::Release);
        app_relay.join().unwrap();
        browser_relay.join().unwrap();
        std::fs::remove_file(socket_path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }
}
