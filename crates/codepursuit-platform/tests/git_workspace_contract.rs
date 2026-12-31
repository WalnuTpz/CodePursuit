use codepursuit_core::{IntentDigest, MAX_MANAGED_BLOB_BYTES, WorkspaceRelativePathV1};
use codepursuit_platform::{
    GitMaterializationPolicy, GitWorkspaceError, ManagedWorkspace, PreparedGitWorkspace,
    ProcessCancellation, ProcessExecutionError, ProcessFilesystemScope, ProcessIntent,
    ProcessNetworkPolicy, ProcessOutput, ProcessSandboxLevel, ProcessStdin, ProcessTermination,
    ReferenceDirectory, capture_git_materialization_policy, list_git_workspace_changes,
    normalize_git_blob, prepare_git_workspace, read_git_workspace_base_entry,
    read_git_workspace_change,
};
use codepursuit_protocol::WorkspaceId;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, Stat, fstat, mkfifoat, open, statat};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const REFUND_H: &[u8] = b"def refund():\n    return 17\n";
const REFUND_ANCESTOR: &[u8] = b"def refund():\n    return 11\n";
const REFUND_INDEX: &[u8] = b"def refund():\n    return 23\n";
const REFUND_WORKTREE: &[u8] = b"def refund():\n    return 29\n";
const RECEIPT_BLOB: &[u8] = b"refund: $Id$\namount: 17\n";
const UNTRACKED: &[u8] = b"private parent note\n";
const ATTRIBUTES: &str = "receipt.txt text eol=crlf ident\n";
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-a05-git-workspace-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

// Fixture commands never inherit the caller's Git configuration, attributes, credentials,
// author, hooks, or environment. Git's unfiltered object reads are the independent H oracle.
fn git_command(repo: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", repo.parent().unwrap())
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "A05 fixture")
        .env("GIT_AUTHOR_EMAIL", "a05@example.invalid")
        .env("GIT_COMMITTER_NAME", "A05 fixture")
        .env("GIT_COMMITTER_EMAIL", "a05@example.invalid")
        .args(arguments);
    command
}

fn checked_git_output(arguments: &[&str], output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(repo: &Path, arguments: &[&str]) -> Vec<u8> {
    checked_git_output(arguments, git_command(repo, arguments).output().unwrap())
}

fn git_without_history_overrides(repo: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git_command(repo, arguments)
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_SHALLOW_FILE", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .output()
        .unwrap();
    checked_git_output(arguments, output)
}

fn git_with_input(repo: &Path, arguments: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = git_command(repo, arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    checked_git_output(arguments, child.wait_with_output().unwrap())
}

fn git_line(repo: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git(repo, arguments))
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

fn raw_blob_oid(repo: &Path, bytes: &[u8]) -> String {
    String::from_utf8(git_with_input(repo, &["hash-object", "--stdin"], bytes))
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

struct RefundRepository {
    _scratch: TestDirectory,
    parent: PathBuf,
    child: PathBuf,
    ancestor: String,
    commit: String,
    refund_blob: String,
    index_blob: String,
    receipt_blob: String,
    additional_paths: Vec<&'static str>,
}

impl RefundRepository {
    // Attributes are committed before any filter driver is configured. This produces an H
    // containing a filter attribute without running a driver during fixture construction.
    fn new(label: &str, extra_attributes: &str, additional_paths: &[&'static str]) -> Self {
        let scratch = TestDirectory::new(label);
        let parent = scratch.0.join("parent");
        let child = scratch.0.join("child");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        // The caller owns the staging root before invoking the production preparation API.
        fs::create_dir(&child).unwrap();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
        git(&parent, &["init", "--quiet", "--object-format=sha1"]);
        for (key, value) in [
            ("core.autocrlf", "false"),
            ("core.eol", "lf"),
            ("core.safecrlf", "false"),
            ("commit.gpgsign", "false"),
            ("gc.auto", "0"),
            ("a05.parent-only", "parent-config-canary"),
            ("remote.origin.url", "https://example.invalid/parent"),
        ] {
            git(&parent, &["config", "--local", key, value]);
        }
        fs::write(parent.join("refund.py"), REFUND_ANCESTOR).unwrap();
        fs::write(
            parent.join("caller.py"),
            b"from refund import refund\nprint(refund())\n",
        )
        .unwrap();
        fs::write(
            parent.join("test_refund.py"),
            b"from refund import refund\nassert refund() == 17\n",
        )
        .unwrap();
        fs::write(parent.join("receipt.txt"), RECEIPT_BLOB).unwrap();
        fs::write(parent.join("plain.txt"), b"plain policy\n").unwrap();
        fs::write(
            parent.join(".gitattributes"),
            format!("{ATTRIBUTES}{extra_attributes}"),
        )
        .unwrap();
        fs::write(parent.join("check.sh"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(parent.join("check.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        for path in additional_paths {
            fs::write(parent.join(path), b"filtered input\n").unwrap();
        }
        git(&parent, &["add", "--all"]);
        git(&parent, &["commit", "--quiet", "-m", "ancestor"]);
        let ancestor = git_line(&parent, &["rev-parse", "HEAD"]);
        fs::write(parent.join("refund.py"), REFUND_H).unwrap();
        git(&parent, &["add", "--", "refund.py"]);
        git(&parent, &["commit", "--quiet", "-m", "H"]);
        let commit = git_line(&parent, &["rev-parse", "HEAD"]);
        let refund_blob = git_line(&parent, &["rev-parse", "HEAD:refund.py"]);
        let receipt_blob = git_line(&parent, &["rev-parse", "HEAD:receipt.txt"]);
        assert_eq!(git(&parent, &["show", "HEAD:refund.py"]), REFUND_H);
        assert_eq!(
            git(&parent, &["cat-file", "blob", "HEAD:receipt.txt"]),
            RECEIPT_BLOB
        );
        assert_eq!(raw_blob_oid(&parent, RECEIPT_BLOB), receipt_blob);

        // H is an ancestor, so accidentally using the parent's current HEAD is observable.
        fs::write(parent.join("refund.py"), b"def refund():\n    return 19\n").unwrap();
        git(&parent, &["add", "--", "refund.py"]);
        git(&parent, &["commit", "--quiet", "-m", "later parent commit"]);
        assert_ne!(git_line(&parent, &["rev-parse", "HEAD"]), commit);
        fs::write(
            parent.join(".git/info/attributes"),
            b"receipt.txt text eol=lf -ident\nplain.txt text eol=crlf\n",
        )
        .unwrap();
        fs::write(parent.join("refund.py"), REFUND_INDEX).unwrap();
        git(&parent, &["add", "--", "refund.py"]);
        fs::write(parent.join("refund.py"), REFUND_WORKTREE).unwrap();
        fs::write(parent.join("untracked.txt"), UNTRACKED).unwrap();
        assert_eq!(git(&parent, &["show", ":refund.py"]), REFUND_INDEX);
        let index_blob = git_line(&parent, &["rev-parse", ":refund.py"]);
        assert_eq!(index_blob, raw_blob_oid(&parent, REFUND_INDEX));
        assert_ne!(index_blob, refund_blob);

        Self {
            _scratch: scratch,
            parent,
            child,
            ancestor,
            commit,
            refund_blob,
            index_blob,
            receipt_blob,
            additional_paths: additional_paths.to_vec(),
        }
    }

    fn tracked_paths(&self) -> Vec<&'static str> {
        let mut paths = vec![
            ".gitattributes",
            "caller.py",
            "check.sh",
            "plain.txt",
            "receipt.txt",
            "refund.py",
            "test_refund.py",
        ];
        paths.extend_from_slice(&self.additional_paths);
        paths
    }

    fn marker(&self) -> PathBuf {
        self.child.join(".a05-filter-ran")
    }

    fn make_shallow_with_missing_ancestor(&self) {
        fs::write(
            self.parent.join(".git/shallow"),
            format!("{}\n", self.commit),
        )
        .unwrap();
        let object = self
            .parent
            .join(".git/objects")
            .join(&self.ancestor[..2])
            .join(&self.ancestor[2..]);
        fs::remove_file(object).unwrap();
        assert_eq!(
            git_line(&self.parent, &["rev-parse", "--is-shallow-repository"]),
            "true"
        );
        assert_eq!(
            git_line(&self.parent, &["rev-list", "--count", &self.commit]),
            "1"
        );
        git(&self.parent, &["cat-file", "-e", &self.commit]);
        let output = git_command(&self.parent, &["cat-file", "-e", &self.ancestor])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "ancestor commit must really be missing"
        );
    }

    // An actual Git object read blocks here until its writer is opened. The process and its
    // cancellation still go through the production preparation and Strong executor.
    fn block_receipt_blob(&self) -> PathBuf {
        let object = self
            .parent
            .join(".git/objects")
            .join(&self.receipt_blob[..2])
            .join(&self.receipt_blob[2..]);
        fs::remove_file(&object).unwrap();
        mkfifoat(CWD, &object, Mode::RUSR | Mode::WUSR).unwrap();
        object
    }

    fn install_filter_driver(&self, repo: &Path) {
        let marker = self.marker();
        // /workspace is the real Strong mount. A read-only normalization cannot create the
        // marker, so the distinct output also makes an executed driver observable in its OID.
        let driver = "printf ran >> /workspace/.a05-filter-ran; printf 'FILTER-EXECUTED\\n'; cat";
        for direction in ["clean", "smudge"] {
            git(
                repo,
                &[
                    "config",
                    "--local",
                    &format!("filter.a05marker.{direction}"),
                    driver,
                ],
            );
        }
        git(
            repo,
            &["config", "--local", "filter.a05marker.required", "true"],
        );
        assert!(!marker.exists());
    }

    fn snapshot_parent(&self) -> ParentSnapshot {
        let git_dir = self.parent.join(".git");
        let mut refs = BTreeMap::new();
        collect_files(&git_dir.join("refs"), &git_dir, &mut refs);
        let packed_refs = git_dir.join("packed-refs");
        if packed_refs.exists() {
            refs.insert(PathBuf::from("packed-refs"), fs::read(packed_refs).unwrap());
        }
        ParentSnapshot {
            head: fs::read(git_dir.join("HEAD")).unwrap(),
            refs,
            index: fs::read(git_dir.join("index")).unwrap(),
            config: (
                fs::read(git_dir.join("config")).unwrap(),
                fs::read(git_dir.join("info/attributes")).unwrap(),
            ),
            worktree: self
                .tracked_paths()
                .into_iter()
                .map(|path| (path, file_state(&self.parent.join(path))))
                .collect(),
            untracked: file_state(&self.parent.join("untracked.txt")),
        }
    }

    fn expected_receipt_worktree(&self) -> Vec<u8> {
        format!("refund: $Id: {} $\r\namount: 17\r\n", self.receipt_blob).into_bytes()
    }

    fn configure_bare_autocrlf(&self) -> String {
        git(
            &self.parent,
            &["config", "--local", "--unset", "core.autocrlf"],
        );
        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(self.parent.join(".git/config"))
            .unwrap();
        config.write_all(b"\n[core]\n\tautocrlf\n").unwrap();
        drop(config);
        git_line(
            &self.parent,
            &["config", "--local", "--bool", "--get", "core.autocrlf"],
        )
    }

    fn change_interpretation_source(&self, repo: &Path) {
        git(repo, &["config", "--local", "core.autocrlf", "false"]);
        git(repo, &["config", "--local", "core.eol", "crlf"]);
        git(repo, &["config", "--local", "core.safecrlf", "true"]);
        self.install_filter_driver(repo);
        fs::write(repo.join(".gitattributes"), b"receipt.txt -text -ident\n").unwrap();
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(
            repo.join(".git/info/attributes"),
            b"receipt.txt -text -ident filter=a05marker\nplain.txt text eol=lf\n",
        )
        .unwrap();
    }

    fn change_later_interpretation_sources(&self) {
        self.change_interpretation_source(&self.parent);
        self.change_interpretation_source(&self.child);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileState {
    bytes: Vec<u8>,
    mode: u32,
}

fn file_state(path: &Path) -> FileState {
    FileState {
        bytes: fs::read(path).unwrap(),
        mode: fs::metadata(path).unwrap().mode() & 0o7777,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RootIdentity {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
}

fn root_identity(path: &Path) -> RootIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    assert!(metadata.file_type().is_dir());
    RootIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: metadata.mode() & 0o7777,
        uid: metadata.uid(),
    }
}

// The six fields match the parent state that a child must leave untouched.
#[derive(Debug, PartialEq, Eq)]
struct ParentSnapshot {
    head: Vec<u8>,
    refs: BTreeMap<PathBuf, Vec<u8>>,
    index: Vec<u8>,
    config: (Vec<u8>, Vec<u8>),
    worktree: BTreeMap<&'static str, FileState>,
    untracked: FileState,
}

fn collect_files(directory: &Path, root: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            collect_files(&path, root, files);
        } else {
            assert!(kind.is_file(), "unexpected non-file in {}", path.display());
            files.insert(
                path.strip_prefix(root).unwrap().to_owned(),
                fs::read(path).unwrap(),
            );
        }
    }
}

fn stored_git_objects(repo: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let git_dir = repo.join(".git");
    let mut objects = BTreeMap::new();
    collect_files(&git_dir.join("objects"), &git_dir, &mut objects);
    objects
}

#[derive(Debug, PartialEq, Eq)]
struct SingleFileRepositorySnapshot {
    head: Vec<u8>,
    refs: BTreeMap<PathBuf, Vec<u8>>,
    packed_refs: Option<Vec<u8>>,
    index: Vec<u8>,
    objects: BTreeMap<PathBuf, Vec<u8>>,
    config: Vec<u8>,
    attributes: FileState,
    file: FileState,
}

fn single_file_repository_snapshot(parent: &Path) -> SingleFileRepositorySnapshot {
    let git_dir = parent.join(".git");
    let mut refs = BTreeMap::new();
    collect_files(&git_dir.join("refs"), &git_dir, &mut refs);
    let packed_refs = match fs::read(git_dir.join("packed-refs")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read packed refs: {error}"),
    };
    SingleFileRepositorySnapshot {
        head: fs::read(git_dir.join("HEAD")).unwrap(),
        refs,
        packed_refs,
        index: fs::read(git_dir.join("index")).unwrap(),
        objects: stored_git_objects(parent),
        config: fs::read(git_dir.join("config")).unwrap(),
        attributes: file_state(&parent.join(".gitattributes")),
        file: file_state(&parent.join("a.txt")),
    }
}

fn object_files(directory: &Path, files: &mut BTreeSet<(u64, u64)>) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            object_files(&path, files);
        } else {
            assert!(kind.is_file(), "unexpected object entry {}", path.display());
            let metadata = entry.metadata().unwrap();
            assert_eq!(metadata.nlink(), 1, "hardlinked {}", path.display());
            files.insert((metadata.dev(), metadata.ino()));
        }
    }
}

fn object_ids(output: &[u8]) -> BTreeSet<String> {
    std::str::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| line.split_once(' ').map_or(line, |(oid, _)| oid).to_owned())
        .collect()
}

fn native_checkout_mode(repo: &RefundRepository) -> u32 {
    let oracle = repo.parent.parent().unwrap().join("native-mode-oracle");
    let arguments = ["clone", "--quiet", "--no-hardlinks", "--no-checkout"];
    let output = git_command(&repo.parent, &arguments)
        .arg(&repo.parent)
        .arg(&oracle)
        .output()
        .unwrap();
    checked_git_output(&arguments, output);
    git(&oracle, &["checkout", "--quiet", "--detach", &repo.commit]);
    assert_eq!(git_line(&oracle, &["rev-parse", "HEAD"]), repo.commit);
    fs::metadata(oracle.join("check.sh")).unwrap().mode() & 0o7777
}

fn assert_independent_checkout(repo: &RefundRepository, autocrlf: bool) {
    let child_git = repo.child.join(".git");
    let parent_git = repo.parent.join(".git");
    assert!(
        fs::symlink_metadata(&child_git)
            .unwrap()
            .file_type()
            .is_dir()
    );
    assert!(!child_git.join("commondir").exists());
    assert!(!child_git.join("objects/info/alternates").exists());
    assert!(!child_git.join("objects/info/http-alternates").exists());
    for path in ["HEAD", "config", "refs", "index"] {
        let parent = fs::metadata(parent_git.join(path)).unwrap();
        let child = fs::metadata(child_git.join(path)).unwrap();
        assert_ne!((parent.dev(), parent.ino()), (child.dev(), child.ino()));
        if path != "refs" {
            assert_eq!(child.nlink(), 1, "hardlinked child Git {path}");
        }
    }
    let child_config = fs::read(child_git.join("config")).unwrap();
    for parent_value in [
        b"parent-config-canary".as_slice(),
        b"https://example.invalid/parent".as_slice(),
    ] {
        assert!(
            !child_config
                .windows(parent_value.len())
                .any(|bytes| bytes == parent_value)
        );
    }
    let mut parent_objects = BTreeSet::new();
    let mut child_objects = BTreeSet::new();
    object_files(&parent_git.join("objects"), &mut parent_objects);
    object_files(&child_git.join("objects"), &mut child_objects);
    assert!(!child_objects.is_empty());
    assert!(parent_objects.is_disjoint(&child_objects));
    let mut parent_refs = BTreeSet::new();
    let mut child_refs = BTreeSet::new();
    object_files(&parent_git.join("refs"), &mut parent_refs);
    object_files(&child_git.join("refs"), &mut child_refs);
    assert!(parent_refs.is_disjoint(&child_refs));

    assert_eq!(git_line(&repo.child, &["rev-parse", "HEAD"]), repo.commit);
    assert_eq!(
        git(&repo.child, &["cat-file", "-t", &repo.ancestor]),
        b"commit\n"
    );
    assert_eq!(
        git(
            &repo.child,
            &["show", &format!("{}:refund.py", repo.ancestor)]
        ),
        REFUND_ANCESTOR
    );
    assert_eq!(
        git(&repo.child, &["cat-file", "blob", &repo.refund_blob]),
        REFUND_H
    );
    let index_blob = git_command(&repo.child, &["cat-file", "-e", &repo.index_blob])
        .output()
        .unwrap();
    assert!(
        !index_blob.status.success(),
        "the parent-only staged refund blob is readable in the child"
    );
    let reachable = object_ids(&git_without_history_overrides(
        &repo.parent,
        &["rev-list", "--objects", &repo.commit],
    ));
    let stored = object_ids(&git(
        &repo.child,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    ));
    assert_eq!(
        stored, reachable,
        "child object store must contain exactly H's closure"
    );
    assert!(git(&repo.child, &["status", "--porcelain"]).is_empty());
    assert!(!repo.child.join("untracked.txt").exists());
    for path in repo.tracked_paths() {
        let parent = fs::metadata(repo.parent.join(path)).unwrap();
        let child = fs::metadata(repo.child.join(path)).unwrap();
        assert_ne!(
            (parent.dev(), parent.ino()),
            (child.dev(), child.ino()),
            "{path}"
        );
        assert_eq!(child.nlink(), 1, "hardlinked child worktree file {path}");
        let expected = if path == "receipt.txt" {
            repo.expected_receipt_worktree()
        } else {
            let blob = git(&repo.parent, &["show", &format!("{}:{path}", repo.commit)]);
            if autocrlf {
                String::from_utf8(blob)
                    .unwrap()
                    .replace('\n', "\r\n")
                    .into_bytes()
            } else {
                blob
            }
        };
        assert_eq!(fs::read(repo.child.join(path)).unwrap(), expected, "{path}");
    }
    assert_eq!(
        fs::metadata(repo.parent.join("check.sh")).unwrap().mode() & 0o7777,
        0o755
    );
    let entry = git(&repo.child, &["ls-tree", &repo.commit, "--", "check.sh"]);
    assert!(entry.starts_with(b"100755 blob "), "{entry:?}");
    let child_mode = fs::metadata(repo.child.join("check.sh")).unwrap().mode() & 0o7777;
    assert_ne!(child_mode & 0o100, 0, "child check.sh must be executable");
    assert_eq!(child_mode, native_checkout_mode(repo));
}

fn execute_strong_child(repo: &RefundRepository) -> Option<ProcessOutput> {
    let canary = repo.parent.join("untracked.txt");
    symlink(&canary, repo.child.join("parent-link")).unwrap();
    let workspace = ManagedWorkspace::open(
        &repo.child,
        WorkspaceId::new("workspace-a05-child".to_owned()).unwrap(),
    )
    .unwrap();
    let script = r#"set -eu
test ! -e "$1"
test ! -r parent-link
test "$(/usr/bin/git rev-parse HEAD)" = "$2"
test -z "$(/usr/bin/git status --porcelain --untracked-files=no)"
printf 'def refund():\n    return 31\n' > refund.py
/usr/bin/git add -- refund.py
/usr/bin/git -c user.name='A05 child' -c user.email=a05@example.invalid -c commit.gpgsign=false commit -q -m child
/usr/bin/git config a05.child-only changed
test "$(/usr/bin/git rev-parse HEAD)" != "$2"
printf 'child-committed\n'
"#;
    let intent = ProcessIntent {
        intent_digest: IntentDigest::new("sha256:a05-git-child".to_owned()).unwrap(),
        argv: vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "a05-child".to_owned(),
            canary.to_str().unwrap().to_owned(),
            repo.commit.clone(),
        ],
        cwd: None,
        environment: workspace.process_environment(),
        stdin: ProcessStdin::Null,
        capture_limit_bytes: 4096,
        timeout: Duration::from_secs(10),
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
    };
    let output = workspace.execute_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    );
    match output {
        Ok(output) => {
            assert_eq!(output.effective_level(), ProcessSandboxLevel::Strong);
            assert_eq!(
                output.termination(),
                ProcessTermination::Exited { code: Some(0) },
                "{}",
                String::from_utf8_lossy(output.stderr().bytes())
            );
            assert_eq!(output.stdout().bytes(), b"child-committed\n");
            Some(output)
        }
        Err(ProcessExecutionError::StrongSandboxUnavailable)
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            None
        }
        Err(error) => panic!("Strong sandbox execution failed: {error}"),
    }
}

struct GitHarness {
    staging: ManagedWorkspace,
    source: ReferenceDirectory,
    policy: GitMaterializationPolicy,
    cancellation: ProcessCancellation,
}

impl GitHarness {
    fn open(repo: &RefundRepository) -> Option<Self> {
        Self::open_roots(&repo.parent, &repo.child)
    }

    fn open_roots(parent: &Path, child: &Path) -> Option<Self> {
        let staging = ManagedWorkspace::open(
            child,
            WorkspaceId::new("workspace-a05-child".to_owned()).unwrap(),
        )
        .unwrap();
        let source = ReferenceDirectory::open("a05-parent", parent).unwrap();
        let cancellation = ProcessCancellation::default();
        let policy = match capture_git_materialization_policy(&source, GIT_TIMEOUT, &cancellation) {
            Ok(policy) => policy,
            Err(GitWorkspaceError::Process {
                source: ProcessExecutionError::StrongSandboxUnavailable,
                ..
            }) if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() => {
                eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
                return None;
            }
            Err(error) => panic!("Git policy capture failed: {error}"),
        };
        Some(Self {
            staging,
            source,
            policy,
            cancellation,
        })
    }

    fn prepare(&self, commit: &str) -> Result<PreparedGitWorkspace, GitWorkspaceError> {
        prepare_git_workspace(
            &self.staging,
            &self.source,
            commit,
            &self.policy,
            GIT_TIMEOUT,
            &self.cancellation,
        )
    }

    fn normalize(
        &self,
        prepared: &PreparedGitWorkspace,
        path: &str,
        bytes: &[u8],
    ) -> Result<String, GitWorkspaceError> {
        normalize_git_blob(
            &self.staging,
            prepared,
            &WorkspaceRelativePathV1::new(path).unwrap(),
            bytes,
            GIT_TIMEOUT,
            &self.cancellation,
        )
    }
}

fn assert_text_auto_preserves_existing_crlf_blob() {
    const ORIGINAL: &[u8] = b"a\r\n";
    const MODIFIED: &[u8] = b"b\r\n";
    let directory = TestDirectory::new("text-auto-crlf");
    let parent = directory.0.join("parent");
    let child = directory.0.join("child");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(&child).unwrap();
    fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
    git(&parent, &["init", "--quiet", "--object-format=sha1"]);
    for (key, value) in [
        ("core.autocrlf", "false"),
        ("core.safecrlf", "false"),
        ("commit.gpgsign", "false"),
        ("gc.auto", "0"),
    ] {
        git(&parent, &["config", "--local", key, value]);
    }

    fs::write(parent.join("a.txt"), ORIGINAL).unwrap();
    git(&parent, &["add", "--", "a.txt"]);
    git(&parent, &["commit", "--quiet", "-m", "existing CRLF"]);
    let original_blob = git_line(&parent, &["rev-parse", "HEAD:a.txt"]);
    assert_eq!(
        git(&parent, &["cat-file", "blob", &original_blob]),
        ORIGINAL
    );

    fs::write(parent.join(".gitattributes"), b"a.txt text=auto\n").unwrap();
    git(&parent, &["add", "--", ".gitattributes"]);
    git(&parent, &["commit", "--quiet", "-m", "H adds text auto"]);
    let commit = git_line(&parent, &["rev-parse", "HEAD"]);
    assert_eq!(
        git(
            &parent,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", &commit]
        ),
        b".gitattributes\n"
    );
    let h_blob = git_line(&parent, &["rev-parse", "HEAD:a.txt"]);
    assert_eq!(h_blob, original_blob);
    assert!(git(&parent, &["status", "--porcelain"]).is_empty());
    let attributes_blob = git_line(&parent, &["rev-parse", "HEAD:.gitattributes"]);
    let parent_before = single_file_repository_snapshot(&parent);

    let Some(harness) = GitHarness::open_roots(&parent, &child) else {
        return;
    };
    let prepared = harness.prepare(&commit).unwrap();
    assert_eq!(fs::read(child.join("a.txt")).unwrap(), ORIGINAL);

    git(&child, &["config", "--local", "core.autocrlf", "true"]);
    fs::write(child.join(".gitattributes"), b"a.txt -text\n").unwrap();
    fs::create_dir_all(child.join(".git/info")).unwrap();
    fs::write(child.join(".git/info/attributes"), b"a.txt -text\n").unwrap();
    git(
        &child,
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{attributes_blob},a.txt"),
        ],
    );
    assert_eq!(git_line(&child, &["rev-parse", ":a.txt"]), attributes_blob);
    assert_ne!(attributes_blob, h_blob);
    let child_index = fs::read(child.join(".git/index")).unwrap();
    let child_config = fs::read(child.join(".git/config")).unwrap();
    let child_objects = stored_git_objects(&child);

    let original_oid = harness.normalize(&prepared, "a.txt", ORIGINAL).unwrap();
    let modified_oid = harness.normalize(&prepared, "a.txt", MODIFIED).unwrap();
    assert_eq!(original_oid, h_blob);
    assert_ne!(modified_oid, h_blob);
    assert_eq!(single_file_repository_snapshot(&parent), parent_before);
    assert_eq!(fs::read(child.join(".git/index")).unwrap(), child_index);
    assert_eq!(fs::read(child.join(".git/config")).unwrap(), child_config);
    assert_eq!(stored_git_objects(&child), child_objects);
    assert_eq!(fs::read(child.join("a.txt")).unwrap(), ORIGINAL);
    assert_eq!(
        fs::read(child.join(".gitattributes")).unwrap(),
        b"a.txt -text\n"
    );
    assert_eq!(
        fs::read(child.join(".git/info/attributes")).unwrap(),
        b"a.txt -text\n"
    );
    for repo in [&parent, &child] {
        let output = git_command(repo, &["cat-file", "-e", &modified_oid])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "normalization must not write the modified blob"
        );
    }

    fs::write(parent.join("a.txt"), ORIGINAL).unwrap();
    git(&parent, &["add", "--", "a.txt"]);
    assert_eq!(git_line(&parent, &["rev-parse", ":a.txt"]), original_oid);
    fs::write(parent.join("a.txt"), MODIFIED).unwrap();
    git(&parent, &["add", "--", "a.txt"]);
    assert_eq!(git_line(&parent, &["rev-parse", ":a.txt"]), modified_oid);
    git(&parent, &["cat-file", "-e", &modified_oid]);
}

#[test]
fn prepared_root_materializes_requested_commit_and_isolates_strong_child() {
    let repo = RefundRepository::new("h-only", "", &[]);
    let root = root_identity(&repo.child);
    assert_eq!(root.mode, 0o755);
    let parent = repo.snapshot_parent();
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    assert_eq!(prepared.commit, repo.commit);
    assert_eq!(prepared.root_binding, *harness.staging.binding());
    assert_eq!(prepared.policy, harness.policy);
    assert_eq!(root_identity(&repo.child), root);
    assert_independent_checkout(&repo, false);
    assert_eq!(repo.snapshot_parent(), parent);

    if execute_strong_child(&repo).is_none() {
        return;
    }
    assert_eq!(repo.snapshot_parent(), parent);
    assert_eq!(root_identity(&repo.child), root);
}

#[test]
fn prepared_git_root_accepts_nested_raw_paths_and_symlinks() {
    let scratch = TestDirectory::new("sync-checkout");
    let parent = scratch.0.join("parent");
    let child = scratch.0.join("child");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&child).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(parent.join("nested")).unwrap();
    fs::create_dir(parent.join("nested/deeper")).unwrap();
    let outside = scratch.0.join("outside");
    fs::write(&outside, b"outside workspace\n").unwrap();
    fs::write(parent.join("nested/file.txt"), b"tracked content\n").unwrap();
    fs::write(parent.join("nested/deeper/file.txt"), b"nested content\n").unwrap();
    let raw_name = std::ffi::OsStr::from_bytes(b"\x80-file.txt");
    fs::write(parent.join("nested").join(raw_name), b"raw path\n").unwrap();
    symlink("../../outside", parent.join("nested/external-link")).unwrap();
    symlink("missing-target", parent.join("nested/dangling-link")).unwrap();
    git(&parent, &["init", "--quiet", "--object-format=sha1"]);
    git(&parent, &["config", "--local", "commit.gpgsign", "false"]);
    git(&parent, &["add", "--all"]);
    git(&parent, &["commit", "--quiet", "-m", "tracked checkout"]);
    let commit = git_line(&parent, &["rev-parse", "HEAD"]);
    let Some(harness) = GitHarness::open_roots(&parent, &child) else {
        return;
    };

    let prepared = harness.prepare(&commit).unwrap();
    assert_eq!(prepared.commit, commit);
    assert_eq!(prepared.root_binding, *harness.staging.binding());
    assert_eq!(
        fs::read(child.join("nested/file.txt")).unwrap(),
        b"tracked content\n"
    );
    assert_eq!(
        fs::read(child.join("nested/deeper/file.txt")).unwrap(),
        b"nested content\n"
    );
    assert_eq!(
        fs::read(child.join("nested").join(raw_name)).unwrap(),
        b"raw path\n"
    );
    assert_eq!(
        fs::read_link(child.join("nested/external-link")).unwrap(),
        PathBuf::from("../../outside")
    );
    assert_eq!(
        fs::read_link(child.join("nested/dangling-link")).unwrap(),
        PathBuf::from("missing-target")
    );
    assert_eq!(fs::read(outside).unwrap(), b"outside workspace\n");
    for name in ["HEAD", "config", "index", "logs/HEAD"] {
        assert!(child.join(".git").join(name).is_file(), "{name}");
    }
    assert!(child.join(".git/refs").is_dir());
    let pack = fs::read_dir(child.join(".git/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    for extension in ["pack", "idx"] {
        assert!(
            pack.iter()
                .any(|path| path.extension().is_some_and(|value| value == extension))
        );
    }
    assert_eq!(git_line(&child, &["rev-parse", "HEAD"]), commit);
    assert!(git(&child, &["status", "--porcelain"]).is_empty());
}

#[test]
fn invalid_base_commit_is_rejected_without_claiming_staging_root() {
    let repo = RefundRepository::new("invalid-commit", "", &[]);
    let root = root_identity(&repo.child);
    let parent = repo.snapshot_parent();
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let absent = "0".repeat(repo.commit.len());
    for commit in [&repo.commit[..12], "HEAD", &repo.refund_blob, &absent] {
        let error = harness.prepare(commit).unwrap_err();
        assert!(
            matches!(
                &error,
                GitWorkspaceError::InvalidCommitOid | GitWorkspaceError::Git { .. }
            ),
            "unexpected error for {commit}: {error:?}"
        );
        assert_eq!(root_identity(&repo.child), root);
        assert_eq!(fs::read_dir(&repo.child).unwrap().count(), 0);
    }
    assert_eq!(repo.snapshot_parent(), parent);
}

#[test]
fn normalization_uses_captured_commit_attributes_and_configuration() {
    let repo = RefundRepository::new("fixed-policy", "", &[]);
    let autocrlf = repo.configure_bare_autocrlf();
    assert_eq!(autocrlf, "true");
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    assert_eq!(harness.policy.autocrlf, autocrlf);
    repo.change_interpretation_source(&repo.parent);
    let before_preparation = repo.snapshot_parent();
    let prepared = harness.prepare(&repo.commit).unwrap();
    assert_independent_checkout(&repo, true);
    assert_eq!(
        fs::read(repo.child.join("plain.txt")).unwrap(),
        b"plain policy\r\n"
    );
    assert_eq!(repo.snapshot_parent(), before_preparation);
    let receipt = repo.expected_receipt_worktree();
    let changed = b"refund: $Id$\namount: 18\n";
    let changed_oid = raw_blob_oid(&repo.parent, changed);
    let plain_crlf = b"plain policy\r\n";
    let plain_oid = raw_blob_oid(&repo.parent, b"plain policy\n");
    assert_ne!(plain_oid, raw_blob_oid(&repo.parent, plain_crlf));
    let assert_interpretation = || {
        assert_eq!(
            harness
                .normalize(&prepared, "receipt.txt", &receipt)
                .unwrap(),
            repo.receipt_blob
        );
        assert_eq!(
            harness
                .normalize(&prepared, "receipt.txt", RECEIPT_BLOB)
                .unwrap(),
            repo.receipt_blob
        );
        assert_eq!(
            harness
                .normalize(&prepared, "receipt.txt", changed)
                .unwrap(),
            changed_oid
        );
        assert_eq!(
            harness
                .normalize(&prepared, "plain.txt", plain_crlf)
                .unwrap(),
            plain_oid
        );
        assert!(!repo.marker().exists());
    };
    assert_interpretation();
    repo.change_later_interpretation_sources();
    let parent = repo.snapshot_parent();
    assert_interpretation();
    assert_eq!(repo.snapshot_parent(), parent);
    assert_text_auto_preserves_existing_crlf_blob();
}

#[test]
fn normalization_rejects_invalid_encoding_and_unsafe_crlf() {
    struct Case {
        label: &'static str,
        attributes: &'static [u8],
        original: &'static [u8],
        invalid: &'static [u8],
        safecrlf: &'static str,
        diagnostic: &'static str,
    }

    let cases = [
        Case {
            label: "invalid-utf16le",
            attributes: b"a.txt text working-tree-encoding=UTF-16LE\n",
            original: b"a\0\n\0",
            invalid: b"\xff",
            safecrlf: "false",
            diagnostic: "failed to encode",
        },
        Case {
            label: "unsafe-crlf",
            attributes: b"a.txt text eol=lf\n",
            original: b"a\n",
            invalid: b"b\r\n",
            safecrlf: "true",
            diagnostic: "CRLF would be replaced",
        },
    ];

    for case in cases {
        let directory = TestDirectory::new(case.label);
        let parent = directory.0.join("parent");
        let child = directory.0.join("child");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(&child).unwrap();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
        git(&parent, &["init", "--quiet", "--object-format=sha1"]);
        for (key, value) in [
            ("core.autocrlf", "false"),
            ("core.eol", "lf"),
            ("core.safecrlf", case.safecrlf),
            ("commit.gpgsign", "false"),
            ("gc.auto", "0"),
        ] {
            git(&parent, &["config", "--local", key, value]);
        }
        fs::write(parent.join(".gitattributes"), case.attributes).unwrap();
        fs::write(parent.join("a.txt"), case.original).unwrap();
        git(&parent, &["add", "--all"]);
        git(&parent, &["commit", "--quiet", "-m", "valid H"]);
        let commit = git_line(&parent, &["rev-parse", "HEAD"]);
        assert_eq!(git(&parent, &["cat-file", "blob", "HEAD:a.txt"]), b"a\n");
        assert!(git(&parent, &["status", "--porcelain"]).is_empty());
        let parent_before = single_file_repository_snapshot(&parent);

        let Some(harness) = GitHarness::open_roots(&parent, &child) else {
            return;
        };
        let prepared = harness.prepare(&commit).unwrap();
        assert_eq!(fs::read(child.join("a.txt")).unwrap(), case.original);
        let child_index = fs::read(child.join(".git/index")).unwrap();
        let child_objects = stored_git_objects(&child);
        let error = harness
            .normalize(&prepared, "a.txt", case.invalid)
            .unwrap_err();
        match error {
            GitWorkspaceError::Git {
                code,
                stderr,
                omitted_bytes,
                ..
            } => {
                assert_eq!(code, Some(128), "{}", case.label);
                assert_eq!(omitted_bytes, 0, "{}", case.label);
                let diagnostic = String::from_utf8_lossy(&stderr);
                assert!(
                    diagnostic.contains("fatal:") && diagnostic.contains(case.diagnostic),
                    "{}: {diagnostic}",
                    case.label
                );
            }
            error => panic!("{}: expected the actual Git failure: {error:?}", case.label),
        }
        assert_eq!(single_file_repository_snapshot(&parent), parent_before);
        assert_eq!(fs::read(child.join(".git/index")).unwrap(), child_index);
        assert_eq!(stored_git_objects(&child), child_objects);
        assert_eq!(fs::read(child.join("a.txt")).unwrap(), case.original);

        fs::write(parent.join("a.txt"), case.invalid).unwrap();
        let oracle = git_command(&parent, &["add", "--", "a.txt"])
            .output()
            .unwrap();
        assert_eq!(oracle.status.code(), Some(128), "{}", case.label);
        let diagnostic = String::from_utf8_lossy(&oracle.stderr);
        assert!(
            diagnostic.contains("fatal:") && diagnostic.contains(case.diagnostic),
            "{}: {diagnostic}",
            case.label
        );
        assert_eq!(
            fs::read(parent.join(".git/index")).unwrap(),
            parent_before.index
        );
        assert_eq!(stored_git_objects(&parent), parent_before.objects);
    }
}

#[test]
fn normalization_reports_p0_materialization_no_space_without_changing_repositories() {
    let repo = RefundRepository::new("p0-tmpfs-capacity", "", &[]);
    let parent = repo.snapshot_parent();
    let parent_objects = stored_git_objects(&repo.parent);
    let root = root_identity(&repo.child);
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    let child_index = fs::read(repo.child.join(".git/index")).unwrap();
    let child_objects = stored_git_objects(&repo.child);
    let child_config = fs::read(repo.child.join(".git/config")).unwrap();
    let child_files: BTreeMap<_, _> = repo
        .tracked_paths()
        .into_iter()
        .map(|path| (path, file_state(&repo.child.join(path))))
        .collect();

    let size = usize::try_from(MAX_MANAGED_BLOB_BYTES).unwrap();
    assert_eq!(size, 64 * 1024 * 1024);
    let bytes = vec![b'x'; size];
    let error = normalize_git_blob(
        &harness.staging,
        &prepared,
        &WorkspaceRelativePathV1::new("refund.py").unwrap(),
        &bytes,
        Duration::from_secs(120),
        &harness.cancellation,
    )
    .unwrap_err();
    match error {
        GitWorkspaceError::Git {
            stage,
            code,
            stderr,
            omitted_bytes,
        } => {
            assert_eq!(stage, "write P0 input");
            assert!(code.is_some_and(|value| value != 0));
            assert_eq!(omitted_bytes, 0);
            let diagnostic = String::from_utf8_lossy(&stderr);
            assert!(
                diagnostic.contains("No space left on device"),
                "missing ENOSPC diagnostic: {diagnostic}"
            );
        }
        error => panic!("expected P0 materialization Git failure: {error:?}"),
    }

    assert_eq!(repo.snapshot_parent(), parent);
    assert_eq!(stored_git_objects(&repo.parent), parent_objects);
    assert_eq!(root_identity(&repo.child), root);
    assert_eq!(
        fs::read(repo.child.join(".git/index")).unwrap(),
        child_index
    );
    assert_eq!(stored_git_objects(&repo.child), child_objects);
    assert_eq!(
        fs::read(repo.child.join(".git/config")).unwrap(),
        child_config
    );
    let actual_child_files: BTreeMap<_, _> = repo
        .tracked_paths()
        .into_iter()
        .map(|path| (path, file_state(&repo.child.join(path))))
        .collect();
    assert_eq!(actual_child_files, child_files);
}

#[test]
fn tracked_external_filter_is_rejected_before_checkout() {
    for (label, attributes) in [
        ("configured-filter", "filtered.trap filter=a05marker\n"),
        ("literal-unset-filter", "filtered.trap filter=unset\n"),
    ] {
        let repo = RefundRepository::new(label, attributes, &["filtered.trap"]);
        repo.install_filter_driver(&repo.parent);
        let root = root_identity(&repo.child);
        let parent = repo.snapshot_parent();
        let Some(harness) = GitHarness::open(&repo) else {
            return;
        };
        let error = harness.prepare(&repo.commit).unwrap_err();
        match (label, error) {
            ("configured-filter", GitWorkspaceError::ExternalFilter { path, value }) => {
                assert_eq!(path, b"filtered.trap");
                assert_eq!(value, b"a05marker");
            }
            (
                "literal-unset-filter",
                GitWorkspaceError::Git {
                    stage,
                    code,
                    stderr,
                    omitted_bytes,
                },
            ) => {
                assert_eq!(stage, "check filter state");
                assert_eq!(code, Some(128));
                assert_eq!(omitted_bytes, 0);
                let diagnostic = String::from_utf8_lossy(&stderr);
                assert!(
                    diagnostic.contains("unset") && diagnostic.contains("smudge"),
                    "missing unset smudge driver diagnostic: {diagnostic}"
                );
            }
            (label, error) => panic!("unexpected filter rejection for {label}: {error:?}"),
        }
        assert!(!repo.child.join("filtered.trap").exists());
        assert!(!repo.marker().exists());
        assert_eq!(root_identity(&repo.child), root);
        assert_eq!(repo.snapshot_parent(), parent);
    }
}

#[test]
fn unset_filter_attribute_does_not_block_checkout() {
    let repo = RefundRepository::new(
        "unset-filter",
        "*.trap filter=a05marker\nunset.trap -filter\n",
        &["unset.trap"],
    );
    repo.install_filter_driver(&repo.parent);
    let root = root_identity(&repo.child);
    let parent = repo.snapshot_parent();
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    harness.prepare(&repo.commit).unwrap();
    assert_independent_checkout(&repo, false);
    assert!(!repo.marker().exists());
    assert_eq!(root_identity(&repo.child), root);
    assert_eq!(repo.snapshot_parent(), parent);
}

#[test]
fn normalization_rejects_external_filter_before_driver_execution() {
    let repo = RefundRepository::new("new-filtered-path", "*.trap filter=a05marker\n", &[]);
    repo.install_filter_driver(&repo.parent);
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    repo.install_filter_driver(&repo.child);
    let parent = repo.snapshot_parent();
    let error = harness
        .normalize(&prepared, "new.trap", b"new input\n")
        .unwrap_err();
    match error {
        GitWorkspaceError::ExternalFilter { path, value } => {
            assert_eq!(path, b"new.trap");
            assert_eq!(value, b"a05marker");
        }
        error => panic!("expected the actual external filter rejection: {error:?}"),
    }
    assert!(!repo.marker().exists());
    assert_eq!(repo.snapshot_parent(), parent);
}

#[test]
fn preparation_failure_retains_caller_owned_root_and_reports_actual_phase() {
    let repo = RefundRepository::new("shallow-missing-ancestor", "", &[]);
    let root = root_identity(&repo.child);
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    repo.make_shallow_with_missing_ancestor();
    let parent = repo.snapshot_parent();
    let shallow = fs::read(repo.parent.join(".git/shallow")).unwrap();
    let error = harness.prepare(&repo.commit).unwrap_err();
    match error {
        GitWorkspaceError::Git { stage, code, .. } => {
            assert_eq!(stage, "import commit objects");
            assert!(code.is_some_and(|value| value != 0));
        }
        error => panic!("expected the real Git import failure: {error:?}"),
    }
    assert!(repo.child.join(".git").is_dir());
    assert_eq!(root_identity(&repo.child), root);
    assert_eq!(repo.snapshot_parent(), parent);
    assert_eq!(fs::read(repo.parent.join(".git/shallow")).unwrap(), shallow);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FifoIdentity {
    dev: u64,
    ino: u64,
    kind: FileType,
}

fn fifo_identity(stat: &Stat) -> FifoIdentity {
    FifoIdentity {
        dev: stat.st_dev,
        ino: stat.st_ino,
        kind: FileType::from_raw_mode(stat.st_mode),
    }
}

fn proc_read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(format!("Permission({})", path.display()))
        }
        Err(error) => Err(format!("Error({}: {error})", path.display())),
    }
}

fn proc_value(path: &Path) -> String {
    match proc_read(path) {
        Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).trim().replace('\n', ";"),
        Ok(None) => "Gone".to_owned(),
        Err(error) => error,
    }
}

#[derive(Clone)]
struct ProcessStamp {
    starttime: u64,
    ppid: u32,
    pgid: u32,
    state: String,
    pidns: String,
}

impl std::fmt::Display for ProcessStamp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "start={},ppid={},pgid={},state={},pidns={}",
            self.starttime, self.ppid, self.pgid, self.state, self.pidns
        )
    }
}

fn process_stamp(pid: u32) -> Result<Option<ProcessStamp>, String> {
    let root = PathBuf::from("/proc").join(pid.to_string());
    let Some(bytes) = proc_read(&root.join("stat"))? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes).map_err(|error| format!("stat UTF-8: {error}"))?;
    let (_, tail) = text
        .rsplit_once(')')
        .ok_or_else(|| "invalid stat command".to_owned())?;
    let fields: Vec<_> = tail.split_whitespace().collect();
    if fields.len() <= 19 {
        return Err("invalid stat fields".to_owned());
    }
    let parse = |index: usize| -> Result<u32, String> {
        fields[index]
            .parse()
            .map_err(|error| format!("invalid stat field: {error}"))
    };
    let pidns = match fs::read_link(root.join("ns/pid")) {
        Ok(link) => link.display().to_string(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "Gone".to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            "Permission".to_owned()
        }
        Err(error) => format!("Error({error})"),
    };
    Ok(Some(ProcessStamp {
        starttime: fields[19]
            .parse()
            .map_err(|error| format!("invalid starttime: {error}"))?,
        ppid: parse(1)?,
        pgid: parse(2)?,
        state: fields[0].to_owned(),
        pidns,
    }))
}

#[derive(Clone)]
struct SeenProcess {
    pid: u32,
    stamp: Result<Option<ProcessStamp>, String>,
    verified: bool,
}

// Follow only children recursively discovered below this test thread.
fn pack_process_chain(children_file: &Path) -> Result<Option<Vec<SeenProcess>>, String> {
    fn append_children(
        path: &Path,
        ancestors: &[SeenProcess],
        pending: &mut Vec<Vec<SeenProcess>>,
    ) -> Result<(), String> {
        let Some(bytes) = proc_read(path)? else {
            return Ok(());
        };
        let text =
            std::str::from_utf8(&bytes).map_err(|error| format!("children UTF-8: {error}"))?;
        for value in text.split_whitespace() {
            let pid: u32 = value
                .parse()
                .map_err(|error| format!("invalid child pid: {error}"))?;
            let mut chain = ancestors.to_vec();
            chain.push(SeenProcess {
                pid,
                stamp: process_stamp(pid),
                verified: false,
            });
            pending.push(chain);
        }
        Ok(())
    }

    let mut pending = Vec::new();
    append_children(children_file, &[], &mut pending)?;
    while let Some(mut chain) = pending.pop() {
        let pid = chain.last().expect("discovered chain is non-empty").pid;
        let now = process_stamp(pid);
        let last = chain.last_mut().expect("discovered chain is non-empty");
        last.verified = matches!((&last.stamp, &now), (Ok(Some(before)), Ok(Some(after))) if before.starttime == after.starttime);
        let process = PathBuf::from("/proc").join(pid.to_string());
        if let Some(command) = proc_read(&process.join("cmdline"))?
            && command
                .split(|byte| *byte == 0)
                .any(|arg| arg == b"pack-objects")
        {
            return Ok(Some(chain));
        }
        append_children(
            &process.join("task").join(pid.to_string()).join("children"),
            &chain,
            &mut pending,
        )?;
    }
    Ok(None)
}

// Keep the original return-time predicate independent of diagnostic identity capture.
fn pack_process_running(children_file: &Path) -> bool {
    fn append_children(path: &Path, pending: &mut Vec<u32>) {
        if let Some(bytes) = proc_read(path).unwrap_or_else(|error| panic!("{error}")) {
            pending.extend(
                std::str::from_utf8(&bytes)
                    .unwrap()
                    .split_whitespace()
                    .map(|pid| pid.parse::<u32>().unwrap()),
            );
        }
    }

    let mut pending = Vec::new();
    append_children(children_file, &mut pending);
    while let Some(pid) = pending.pop() {
        let process = PathBuf::from("/proc").join(pid.to_string());
        if let Some(command) =
            proc_read(&process.join("cmdline")).unwrap_or_else(|error| panic!("{error}"))
            && command
                .split(|byte| *byte == 0)
                .any(|arg| arg == b"pack-objects")
        {
            return true;
        }
        append_children(
            &process.join("task").join(pid.to_string()).join("children"),
            &mut pending,
        );
    }
    false
}

struct OwnedProcess {
    seen: SeenProcess,
    owned: bool,
    pidfd: Option<OwnedFd>,
    pidfd_status: String,
}

fn retain_test_chain(chain: Vec<SeenProcess>, test_tgid: u32, test_tid: u32) -> Vec<OwnedProcess> {
    let mut expected_parent = test_tgid;
    let mut owned = true;
    chain
        .into_iter()
        .map(|seen| {
            let verified = match &seen.stamp {
                Ok(Some(stamp)) => stamp.ppid == expected_parent,
                _ => false,
            };
            owned &= verified && seen.verified && seen.pid != test_tgid && seen.pid != test_tid;
            expected_parent = seen.pid;
            let mut status = "UnverifiedAncestry".to_owned();
            let mut retained = None;
            if owned {
                let pid = i32::try_from(seen.pid).ok().and_then(Pid::from_raw);
                match pid.map(|pid| pidfd_open(pid, PidfdFlags::empty())) {
                    Some(Ok(fd)) => {
                        let after = process_stamp(seen.pid);
                        if matches!((&seen.stamp, &after), (Ok(Some(before)), Ok(Some(now))) if before.starttime == now.starttime) {
                            status = "Retained".to_owned();
                            retained = Some(fd);
                        } else {
                            status = format!("IdentityChanged(after={})", stamp_value(&after));
                            owned = false;
                        }
                    }
                    Some(Err(Errno::SRCH)) => status = "Gone".to_owned(),
                    Some(Err(Errno::PERM | Errno::ACCESS)) => status = "Permission".to_owned(),
                    Some(Err(error)) => status = format!("Error({error})"),
                    None => status = "InvalidPid".to_owned(),
                }
            }
            OwnedProcess {
                seen,
                owned,
                pidfd: retained,
                pidfd_status: status,
            }
        })
        .collect()
}

fn stamp_value(stamp: &Result<Option<ProcessStamp>, String>) -> String {
    match stamp {
        Ok(Some(stamp)) => stamp.to_string(),
        Ok(None) => "Gone".to_owned(),
        Err(error) => error.clone(),
    }
}

fn fifo_fd_visibility(pid: u32, fifo: FifoIdentity) -> String {
    let root = PathBuf::from("/proc").join(pid.to_string());
    let entries = match fs::read_dir(root.join("fd")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return "Gone".to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return "Permission".to_owned();
        }
        Err(error) => return format!("Error({error})"),
    };
    let mut matches = Vec::new();
    let (mut gone, mut permission, mut errors) = (0, 0, 0);
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                gone += 1;
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                permission += 1;
                continue;
            }
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        match fs::metadata(entry.path()) {
            Ok(metadata) if metadata.dev() == fifo.dev && metadata.ino() == fifo.ino => {
                let fd = entry.file_name().to_string_lossy().into_owned();
                let info = proc_value(&root.join("fdinfo").join(&fd));
                matches.push(format!("{fd}:mode={:o},info={info}", metadata.mode()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => gone += 1,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => permission += 1,
            Err(_) => errors += 1,
        }
    }
    format!("matches={matches:?},Gone={gone},Permission={permission},errors={errors}")
}

#[derive(Clone, Copy, Debug)]
enum PidfdObservation {
    Alive,
    Exited,
    Unknown,
}

fn poll_owned_once(chain: &[OwnedProcess]) -> (Vec<String>, Vec<bool>, Vec<PidfdObservation>) {
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut polls = Vec::new();
    let mut live = Vec::new();
    let mut observations = Vec::new();
    for process in chain {
        let (eligible, observation, poll_status) = match &process.pidfd {
            Some(fd) => {
                let mut fds = [PollFd::new(fd, PollFlags::IN)];
                match poll(&mut fds, Some(&zero)) {
                    Ok(0) => (true, PidfdObservation::Alive, "Alive".to_owned()),
                    Ok(_)
                        if fds[0]
                            .revents()
                            .intersects(PollFlags::ERR | PollFlags::NVAL) =>
                    {
                        (
                            true,
                            PidfdObservation::Unknown,
                            format!("Unknown({:?})", fds[0].revents()),
                        )
                    }
                    Ok(_) if fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP) => (
                        false,
                        PidfdObservation::Exited,
                        format!("Exited({:?})", fds[0].revents()),
                    ),
                    Ok(_) => (
                        true,
                        PidfdObservation::Unknown,
                        format!("Unknown({:?})", fds[0].revents()),
                    ),
                    Err(error) => (true, PidfdObservation::Unknown, format!("Error({error})")),
                }
            }
            None => (false, PidfdObservation::Unknown, "NoPidfd".to_owned()),
        };
        polls.push(format!("pid={}:{poll_status}", process.seen.pid));
        live.push(eligible);
        observations.push(observation);
    }
    (polls, live, observations)
}

fn describe_owned(chain: &[OwnedProcess], fifo: FifoIdentity) -> Vec<String> {
    let mut reports = Vec::new();
    for process in chain {
        let current = process_stamp(process.seen.pid);
        let same = matches!((&process.seen.stamp, &current), (Ok(Some(before)), Ok(Some(now))) if before.starttime == now.starttime);
        let root = PathBuf::from("/proc").join(process.seen.pid.to_string());
        let (mut wchan, mut fds) = if same && process.owned {
            (
                proc_value(&root.join("wchan")),
                fifo_fd_visibility(process.seen.pid, fifo),
            )
        } else {
            (
                "NotObserved(identity unavailable or changed)".to_owned(),
                "NotObserved".to_owned(),
            )
        };
        let end = process_stamp(process.seen.pid);
        let stable = matches!((&process.seen.stamp, &end), (Ok(Some(before)), Ok(Some(after))) if before.starttime == after.starttime);
        if !stable {
            wchan = "NotObserved(identity changed during snapshot)".to_owned();
            fds = "NotObserved".to_owned();
        }
        reports.push(format!(
            "{{pid={},owned={},seen={},pidfd={},now={},end={},wchan={},fifo_fds={}}}",
            process.seen.pid,
            process.owned,
            stamp_value(&process.seen.stamp),
            process.pidfd_status,
            stamp_value(&current),
            stamp_value(&end),
            wchan,
            fds
        ));
    }
    reports
}

fn cleanup_owned(chain: &[OwnedProcess], live: &[bool]) -> (Vec<String>, bool) {
    let mut reports = Vec::new();
    let mut complete = true;
    for (process, eligible) in chain.iter().zip(live).rev() {
        if *eligible && let Some(fd) = &process.pidfd {
            match pidfd_send_signal(fd, Signal::KILL) {
                Ok(()) => reports.push(format!("pid={}:kill=sent", process.seen.pid)),
                Err(Errno::SRCH) => reports.push(format!("pid={}:kill=Gone", process.seen.pid)),
                Err(Errno::PERM | Errno::ACCESS) => {
                    reports.push(format!("pid={}:kill=Permission", process.seen.pid));
                }
                Err(error) => reports.push(format!("pid={}:kill=Error({error})", process.seen.pid)),
            }
        }
    }
    let timeout = Timespec {
        tv_sec: 3,
        tv_nsec: 0,
    };
    for (process, eligible) in chain.iter().zip(live).rev() {
        if *eligible && let Some(fd) = &process.pidfd {
            let mut fds = [PollFd::new(fd, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(n)
                    if n > 0
                        && !fds[0]
                            .revents()
                            .intersects(PollFlags::ERR | PollFlags::NVAL)
                        && fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP) =>
                {
                    reports.push(format!("pid={}:wait=Exited", process.seen.pid));
                }
                Ok(0) => {
                    complete = false;
                    reports.push(format!("pid={}:wait=StillAlive", process.seen.pid));
                }
                Ok(_) => {
                    complete = false;
                    reports.push(format!(
                        "pid={}:wait=Unknown({:?})",
                        process.seen.pid,
                        fds[0].revents()
                    ));
                }
                Err(error) => {
                    complete = false;
                    reports.push(format!("pid={}:wait=Error({error})", process.seen.pid));
                }
            }
        }
    }
    (reports, complete)
}

#[test]
fn cancellation_and_deadline_preserve_actual_process_outcome_and_caller_owned_root() {
    for cancel in [true, false] {
        let label = if cancel {
            "cancel-import"
        } else {
            "deadline-import"
        };
        let repo = RefundRepository::new(label, "", &[]);
        let root = root_identity(&repo.child);
        let Some(harness) = GitHarness::open(&repo) else {
            return;
        };
        let blocked_object = repo.block_receipt_blob();
        let initial_fifo =
            fifo_identity(&statat(CWD, &blocked_object, AtFlags::SYMLINK_NOFOLLOW).unwrap());
        assert_eq!(initial_fifo.kind, FileType::Fifo);
        let parent = repo.snapshot_parent();
        let cancellation = ProcessCancellation::default();
        let watcher_cancellation = cancellation.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let watcher_finished = Arc::clone(&finished);
        let thread_link = fs::read_link("/proc/thread-self").unwrap();
        let test_tid: u32 = thread_link
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let test_tgid = std::process::id();
        let children_file = PathBuf::from("/proc").join(thread_link).join("children");
        let watcher_children = children_file.clone();
        let watcher = thread::spawn(move || {
            while !watcher_finished.load(Ordering::Acquire) {
                match pack_process_chain(&watcher_children) {
                    Ok(Some(chain)) => {
                        let owned = retain_test_chain(chain, test_tgid, test_tid);
                        if cancel {
                            watcher_cancellation.cancel();
                        }
                        return (true, owned, None);
                    }
                    Ok(None) => {}
                    Err(error) => return (false, Vec::new(), Some(error)),
                }
                thread::sleep(Duration::from_millis(10));
            }
            (false, Vec::new(), None)
        });
        let result = prepare_git_workspace(
            &harness.staging,
            &harness.source,
            &repo.commit,
            &harness.policy,
            if cancel {
                GIT_TIMEOUT
            } else {
                Duration::from_secs(10)
            },
            &cancellation,
        );
        let returned = Instant::now();
        finished.store(true, Ordering::Release);
        let (saw_pack, owned, watch_error) = match watcher.join() {
            Ok(result) => result,
            Err(_) => (false, Vec::new(), Some("WatcherPanicked".to_owned())),
        };
        let joined_us = returned.elapsed().as_micros();
        let (polls, live, observations) = poll_owned_once(&owned);
        let pack_observation = owned
            .last()
            .zip(observations.last())
            .filter(|(process, _)| process.owned && process.pidfd.is_some())
            .map_or(PidfdObservation::Unknown, |(_, observation)| *observation);
        let poll_us = returned.elapsed().as_micros();
        let pack_absent = std::panic::catch_unwind(|| !pack_process_running(&children_file));
        let pack_us = returned.elapsed().as_micros();
        let writer = open(
            &blocked_object,
            OFlags::WRONLY | OFlags::NONBLOCK,
            Mode::empty(),
        );
        let fifo_no_reader = matches!(&writer, Err(Errno::NXIO));
        let writer_detail = match &writer {
            Ok(fd) => match fstat(fd) {
                Ok(stat) => {
                    let identity = fifo_identity(&stat);
                    format!("Opened({identity:?},same={})", identity == initial_fifo)
                }
                Err(error) => format!("Opened(fstat=Error({error}))"),
            },
            Err(Errno::NXIO) => "NoReader".to_owned(),
            Err(Errno::NOENT) => "Gone".to_owned(),
            Err(Errno::PERM | Errno::ACCESS) => "Permission".to_owned(),
            Err(error) => format!("Error({error})"),
        };
        let writer_error = match &writer {
            Err(Errno::NXIO) | Ok(_) => None,
            Err(error) => Some(*error),
        };
        drop(writer);
        let writer_us = returned.elapsed().as_micros();
        let processes = describe_owned(&owned, initial_fifo);
        let self_fds = fifo_fd_visibility(test_tgid, initial_fifo);
        let fifo_after = match statat(CWD, &blocked_object, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => format!("{:?}", fifo_identity(&stat)),
            Err(Errno::NOENT) => "Gone".to_owned(),
            Err(Errno::PERM | Errno::ACCESS) => "Permission".to_owned(),
            Err(error) => format!("Error({error})"),
        };
        let described_us = returned.elapsed().as_micros();
        let (cleanup, cleanup_complete) = cleanup_owned(&owned, &live);
        let pack_detail = match &pack_absent {
            Ok(absent) => absent.to_string(),
            Err(_) => "Panicked".to_owned(),
        };
        eprintln!(
            "a05_fifo_diag label={label} us=join:{joined_us},poll:{poll_us},pack:{pack_us},writer:{writer_us},describe:{described_us} fifo_initial={initial_fifo:?} fifo_after={fifo_after} self_fds={self_fds} watch={watch_error:?} polls={polls:?} pack_poll={pack_observation:?} processes={processes:?} pack_absent={pack_detail} writer={writer_detail} cleanup={cleanup:?}"
        );
        assert!(saw_pack, "the Git import did not start: {result:?}");
        let error = result.unwrap_err();
        if cancel {
            assert!(
                matches!(
                    &error,
                    GitWorkspaceError::Cancelled {
                        stage: "import commit objects"
                    }
                ),
                "actual cancellation outcome: {error:?}"
            );
        } else {
            assert!(
                matches!(
                    &error,
                    GitWorkspaceError::TimedOut {
                        stage: "import commit objects"
                    }
                ),
                "actual deadline outcome: {error:?}"
            );
        }
        let pack_absent = match pack_absent {
            Ok(absent) => absent,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        assert!(pack_absent, "the Git pack process survived");
        if let Some(error) = writer_error {
            panic!("check blocked object reader: {error}");
        }
        assert!(
            fifo_no_reader,
            "a Git process still has the blocked object open"
        );
        match pack_observation {
            PidfdObservation::Exited => {}
            PidfdObservation::Alive => {
                panic!("captured pack process was alive when preparation returned");
            }
            PidfdObservation::Unknown => {
                panic!("captured pack exit evidence unavailable at return: {polls:?}");
            }
        }
        assert!(
            cleanup_complete,
            "owned process cleanup did not reach exit: {cleanup:?}"
        );
        assert_eq!(root_identity(&repo.child), root);
        assert_eq!(repo.snapshot_parent(), parent);
    }
}

#[test]
fn change_preview_uses_fixed_h_and_streams_complete_current_diff() {
    let repo = RefundRepository::new("change-preview", "", &[]);
    let parent_before = repo.snapshot_parent();
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    fs::write(
        repo.child.join("refund.py"),
        b"def refund():\n    return 31\n",
    )
    .unwrap();
    git(&repo.child, &["add", "refund.py"]);
    git(&repo.child, &["commit", "-qm", "child intermediate"]);
    fs::write(
        repo.child.join("refund.py"),
        b"def refund():\n    return 37\n",
    )
    .unwrap();
    fs::remove_file(repo.child.join("plain.txt")).unwrap();
    fs::write(repo.child.join("new.txt"), "new € candidate\n".repeat(9000)).unwrap();
    fs::write(repo.child.join("index-only.txt"), "absent candidate").unwrap();
    git(&repo.child, &["add", "index-only.txt"]);
    fs::remove_file(repo.child.join("index-only.txt")).unwrap();
    repo.change_interpretation_source(&repo.child);
    let index = fs::read(repo.child.join(".git/index")).unwrap();
    let objects = stored_git_objects(&repo.child);
    let list = list_git_workspace_changes(
        &harness.staging,
        &prepared,
        GIT_TIMEOUT,
        &harness.cancellation,
    )
    .unwrap();
    assert!(
        list.iter()
            .any(|entry| entry.path == "refund.py" && entry.status == "M")
    );
    assert!(
        list.iter()
            .any(|entry| entry.path == "plain.txt" && entry.status == "D")
    );
    assert!(!list.iter().any(|entry| entry.path == "receipt.txt"
        || entry.path == "index-only.txt"
        || entry.path.starts_with(".git/")));
    let read = |path: &str| {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = Arc::clone(&bytes);
        read_git_workspace_change(
            &harness.staging,
            &prepared,
            list.iter().find(|entry| entry.path == path).unwrap(),
            GIT_TIMEOUT,
            &harness.cancellation,
            move |chunk| output.lock().unwrap().extend(chunk),
        )
        .unwrap();
        let bytes = bytes.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    };
    let patch = read("refund.py");
    assert!(patch.contains("-    return 17") && patch.contains("+    return 37"));
    assert!(!patch.contains("return 31"));
    let added = read("new.txt");
    assert!(added.len() > 64 * 1024);
    assert_eq!(added.matches("+new € candidate").count(), 9000);
    assert!(!repo.child.join(".a05-filter-ran").exists());
    assert_eq!(fs::read(repo.child.join(".git/index")).unwrap(), index);
    assert_eq!(stored_git_objects(&repo.child), objects);
    assert_eq!(repo.snapshot_parent(), parent_before);
}

#[test]
fn change_preview_lists_special_files_without_following_or_blocking() {
    let repo = RefundRepository::new("change-special", "", &[]);
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    symlink("/outside/secret", repo.child.join("new-link")).unwrap();
    mkfifoat(CWD, repo.child.join("pipe"), Mode::RUSR | Mode::WUSR).unwrap();
    fs::write(
        repo.child.join(".gitignore"),
        "ignored/\nplain.txt\n*-pipe\n!visible-pipe\n",
    )
    .unwrap();
    fs::remove_file(repo.child.join("plain.txt")).unwrap();
    for name in ["plain.txt", "visible-pipe", ":pipe\nwith-newline"] {
        mkfifoat(CWD, repo.child.join(name), Mode::RUSR | Mode::WUSR).unwrap();
    }
    fs::create_dir(repo.child.join("ignored")).unwrap();
    fs::write(repo.child.join("ignored/output"), "not in scope").unwrap();
    mkfifoat(
        CWD,
        repo.child.join("ignored/pipe"),
        Mode::RUSR | Mode::WUSR,
    )
    .unwrap();
    fs::set_permissions(
        repo.child.join("check.sh"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let list = list_git_workspace_changes(
        &harness.staging,
        &prepared,
        GIT_TIMEOUT,
        &harness.cancellation,
    )
    .unwrap();
    assert!(!list.iter().any(|entry| entry.path.starts_with("ignored/")));
    for name in ["visible-pipe", ":pipe\nwith-newline"] {
        assert!(
            list.iter()
                .any(|entry| entry.path == name && entry.new_mode == "other")
        );
    }
    assert!(list.iter().any(|entry| entry.path == "plain.txt"
        && entry.old_mode == "100644"
        && entry.new_mode == "other"
        && entry.status == "T"));
    assert!(list.iter().any(|entry| entry.path == "check.sh"
        && entry.old_mode == "100755"
        && entry.new_mode == "100644"));
    assert!(
        list.iter()
            .any(|entry| entry.path == "new-link" && entry.new_mode == "120000")
    );
    let fifo = list.iter().find(|entry| entry.path == "pipe").unwrap();
    assert_eq!(fifo.new_mode, "other");
    assert!(matches!(
        read_git_workspace_change(
            &harness.staging,
            &prepared,
            fifo,
            GIT_TIMEOUT,
            &harness.cancellation,
            |_| {}
        ),
        Err(GitWorkspaceError::UnsupportedTreeEntry { .. })
    ));
    let link = list.iter().find(|entry| entry.path == "new-link").unwrap();
    let text = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&text);
    read_git_workspace_change(
        &harness.staging,
        &prepared,
        link,
        GIT_TIMEOUT,
        &harness.cancellation,
        move |bytes| sink.lock().unwrap().extend(bytes),
    )
    .unwrap();
    let bytes = text.lock().unwrap();
    let diff = std::str::from_utf8(&bytes).unwrap();
    assert!(diff.contains("new file mode 120000") && diff.contains("+/outside/secret"));
}

#[test]
fn change_preview_ignored_special_files_do_not_consume_list_budget() {
    let mut repo = RefundRepository::new("change-ignored-special-limit", "", &[]);
    fs::write(repo.parent.join(".gitignore"), "cache/\n").unwrap();
    git(&repo.parent, &["add", "--", ".gitignore"]);
    git(
        &repo.parent,
        &[
            "commit",
            "--quiet",
            "--only",
            "-m",
            "ignore cache",
            "--",
            ".gitignore",
        ],
    );
    repo.commit = git_line(&repo.parent, &["rev-parse", "HEAD"]);
    let parent_before = repo.snapshot_parent();
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    fs::write(
        repo.child.join("refund.py"),
        b"def refund():\n    return 37\n",
    )
    .unwrap();
    fs::create_dir(repo.child.join("cache")).unwrap();
    for index in 0..1200 {
        mkfifoat(
            CWD,
            repo.child
                .join(format!("cache/{index:04}-{}", "x".repeat(220))),
            Mode::RUSR | Mode::WUSR,
        )
        .unwrap();
    }
    let list = list_git_workspace_changes(
        &harness.staging,
        &prepared,
        GIT_TIMEOUT,
        &harness.cancellation,
    )
    .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].path, "refund.py");
    let text = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&text);
    read_git_workspace_change(
        &harness.staging,
        &prepared,
        &list[0],
        GIT_TIMEOUT,
        &harness.cancellation,
        move |bytes| sink.lock().unwrap().extend(bytes),
    )
    .unwrap();
    assert!(
        std::str::from_utf8(&text.lock().unwrap())
            .unwrap()
            .contains("+    return 37")
    );
    // The same paths must still hit the manifest bound when they are in scope.
    fs::write(repo.child.join(".gitignore"), "").unwrap();
    assert!(matches!(
        list_git_workspace_changes(
            &harness.staging,
            &prepared,
            GIT_TIMEOUT,
            &harness.cancellation
        ),
        Err(GitWorkspaceError::OutputIncomplete {
            stage: "classify special files"
        })
    ));
    assert_eq!(repo.snapshot_parent(), parent_before);
}

#[test]
fn change_preview_rejects_incomplete_file_list() {
    let repo = RefundRepository::new("change-list-limit", "", &[]);
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    for index in 0..1200 {
        fs::write(
            repo.child
                .join(format!("new-{index:04}-{}", "x".repeat(220))),
            "",
        )
        .unwrap();
    }
    assert!(matches!(
        list_git_workspace_changes(
            &harness.staging,
            &prepared,
            GIT_TIMEOUT,
            &harness.cancellation
        ),
        Err(GitWorkspaceError::OutputIncomplete { .. })
    ));
}

#[test]
fn original_entry_uses_fixed_h_not_child_head_index_or_unix_permission_mask() {
    let repo = RefundRepository::new("original-entry", "", &["tab\tname.txt"]);
    let Some(harness) = GitHarness::open(&repo) else {
        return;
    };
    let prepared = harness.prepare(&repo.commit).unwrap();
    let parent_before = repo.snapshot_parent();
    fs::write(
        repo.child.join("refund.py"),
        b"def refund():\n    return 31\n",
    )
    .unwrap();
    git(&repo.child, &["add", "refund.py"]);
    git(&repo.child, &["commit", "--quiet", "-m", "child change"]);
    fs::set_permissions(
        repo.child.join("check.sh"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let index = fs::read(repo.child.join(".git/index")).unwrap();
    let objects = stored_git_objects(&repo.child);
    let read = |path: &str| {
        read_git_workspace_base_entry(
            &harness.staging,
            &prepared,
            &WorkspaceRelativePathV1::new(path).unwrap(),
            GIT_TIMEOUT,
            &harness.cancellation,
        )
        .unwrap()
    };
    let refund = read("refund.py").unwrap();
    assert_eq!(refund.object_oid, repo.refund_blob);
    assert_eq!(refund.mode, "100644");
    assert_eq!(read("check.sh").unwrap().mode, "100755");
    assert_eq!(read("tab\tname.txt").unwrap().mode, "100644");
    assert!(read("absent.txt").is_none());
    assert_eq!(fs::read(repo.child.join(".git/index")).unwrap(), index);
    assert_eq!(stored_git_objects(&repo.child), objects);
    assert_eq!(repo.snapshot_parent(), parent_before);
}
