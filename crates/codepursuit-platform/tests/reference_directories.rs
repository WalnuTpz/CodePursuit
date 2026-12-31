use codepursuit_core::{IntentDigest, WorkspaceRelativePathV1};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessExecutionError, ProcessExecutionSources,
    ProcessFilesystemScope, ProcessIntent, ProcessNetworkPolicy, ProcessOutput,
    ProcessSandboxLevel, ProcessStdin, ProcessTermination, ReferenceDirectory,
    ReferenceDirectoryError, WorkspaceFsError, reject_reference_overlaps,
    reject_workspace_overlaps,
};
use codepursuit_protocol::WorkspaceId;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-reference-directories-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn workspace(root: &Path, id: &str) -> ManagedWorkspace {
    ManagedWorkspace::open(root, WorkspaceId::new(id.to_owned()).unwrap()).unwrap()
}

fn intent(argv: &[&str]) -> ProcessIntent {
    ProcessIntent {
        intent_digest: IntentDigest::new("sha256:reference-directory-test".to_owned()).unwrap(),
        argv: argv.iter().map(|value| (*value).to_owned()).collect(),
        cwd: None,
        environment: BTreeMap::new(),
        stdin: ProcessStdin::Null,
        capture_limit_bytes: 4096,
        timeout: Duration::from_secs(3),
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
    }
}

#[test]
fn reference_directory_opens_anchored_reader_and_persists_stable_identity_bytes() {
    let directory = TestDirectory::new("reader");
    let workspace_root = directory.path().join("workspace");
    let reference_root = directory.path().join("library");
    fs::create_dir(&workspace_root).unwrap();
    fs::create_dir(&reference_root).unwrap();
    fs::write(
        reference_root.join("lib.rs"),
        b"pub fn version() -> u8 { 7 }\n",
    )
    .unwrap();

    let first = ReferenceDirectory::open("shared_lib", &reference_root).unwrap();
    let reopened = ReferenceDirectory::open("shared_lib", &reference_root).unwrap();
    assert_eq!(first.id(), "shared_lib");
    assert_eq!(first.root_path(), reference_root.as_path());
    assert_eq!(first.root_identity(), reopened.root_identity());
    assert!(
        first
            .root_identity()
            .as_bytes()
            .starts_with(b"linux-root-v1\0")
    );
    let bytes = first
        .reader()
        .read_bounded(&WorkspaceRelativePathV1::new("lib.rs").unwrap(), 1024)
        .unwrap();
    assert_eq!(bytes.bytes(), b"pub fn version() -> u8 { 7 }\n");

    let workspace = workspace(&workspace_root, "reference-directory-reader");
    assert!(reject_reference_overlaps(&workspace, std::slice::from_ref(&first)).is_ok());
}

#[test]
fn reference_directories_reject_invalid_ids_paths_and_evident_overlap() {
    let directory = TestDirectory::new("validation");
    let workspace_root = directory.path().join("workspace");
    let reference_root = directory.path().join("library");
    fs::create_dir(&workspace_root).unwrap();
    fs::create_dir(&reference_root).unwrap();
    let workspace = workspace(&workspace_root, "reference-directory-overlap");

    let invalid_ids = ["", "../escape", "one/two", "with space"]
        .into_iter()
        .map(str::to_owned)
        .chain(std::iter::once("x".repeat(65)));
    for id in invalid_ids {
        assert!(matches!(
            ReferenceDirectory::open(&id, &reference_root),
            Err(ReferenceDirectoryError::InvalidId(_))
        ));
    }
    assert!(matches!(
        ReferenceDirectory::open("relative", "relative/path"),
        Err(ReferenceDirectoryError::RootPathNotAbsolute(_))
    ));

    let guarded_reference = ReferenceDirectory::open("guarded", &reference_root).unwrap();
    let guarded_references = [guarded_reference];
    let guarded_roots = [&workspace];
    let guarded_sources = ProcessExecutionSources::new(
        &guarded_roots,
        &guarded_references,
        workspace.binding().workspace_id(),
    );
    assert!(matches!(
        workspace.execute_process_with_sources(
            &intent(&["/bin/true"]),
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            &guarded_sources,
            |_| {},
        ),
        Err(ProcessExecutionError::ReferenceDirectoriesRequireStrong)
    ));

    let same_workspace = ReferenceDirectory::open("same", &workspace_root).unwrap();
    assert!(matches!(
        reject_reference_overlaps(&workspace, &[same_workspace]),
        Err(ReferenceDirectoryError::OverlappingRoots { .. })
    ));

    let child_root = reference_root.join("nested");
    fs::create_dir_all(&child_root).unwrap();
    let parent = ReferenceDirectory::open("parent", &reference_root).unwrap();
    let child = ReferenceDirectory::open("child", &child_root).unwrap();
    assert!(matches!(
        reject_reference_overlaps(&workspace, &[parent, child]),
        Err(ReferenceDirectoryError::OverlappingRoots { .. })
    ));

    let duplicate_a = ReferenceDirectory::open("duplicate", &reference_root).unwrap();
    let duplicate_b = ReferenceDirectory::open("duplicate", &child_root).unwrap();
    assert!(matches!(
        reject_reference_overlaps(&workspace, &[duplicate_a, duplicate_b]),
        Err(ReferenceDirectoryError::DuplicateId(_))
    ));
}

#[test]
fn writable_roots_reject_duplicate_ids_and_parent_child_overlaps() {
    let directory = TestDirectory::new("workspace-overlap");
    let primary_root = directory.path().join("workspace");
    let nested_root = primary_root.join("nested");
    let other_root = directory.path().join("other");
    fs::create_dir_all(&nested_root).unwrap();
    fs::create_dir(&other_root).unwrap();

    let primary = workspace(&primary_root, "primary");
    let same_root = workspace(&primary_root, "linked");
    assert!(matches!(
        reject_workspace_overlaps(&[&primary, &same_root], &[]),
        Err(ReferenceDirectoryError::WorkspaceRootsOverlap { .. })
    ));

    let nested = workspace(&nested_root, "nested");
    assert!(matches!(
        reject_workspace_overlaps(&[&primary, &nested], &[]),
        Err(ReferenceDirectoryError::WorkspaceRootsOverlap { .. })
    ));

    let duplicate_id = workspace(&other_root, "primary");
    assert!(matches!(
        reject_workspace_overlaps(&[&primary, &duplicate_id], &[]),
        Err(ReferenceDirectoryError::DuplicateWorkspaceId(_))
    ));
}

#[test]
fn reference_reader_rejects_replacement_of_its_named_root() {
    let directory = TestDirectory::new("root-replacement");
    let reference_root = directory.path().join("library");
    let replaced_root = directory.path().join("library-before-replacement");
    fs::create_dir(&reference_root).unwrap();
    fs::write(reference_root.join("lib.rs"), b"original\n").unwrap();
    let reference = ReferenceDirectory::open("shared_lib", &reference_root).unwrap();

    fs::rename(&reference_root, &replaced_root).unwrap();
    fs::create_dir(&reference_root).unwrap();
    fs::write(reference_root.join("lib.rs"), b"replacement\n").unwrap();

    assert!(matches!(
        reference
            .reader()
            .read_bounded(&WorkspaceRelativePathV1::new("lib.rs").unwrap(), 1024),
        Err(WorkspaceFsError::WorkspaceRootChanged)
    ));
}

#[test]
fn strong_foreground_background_and_pty_mount_references_read_only() {
    let directory = TestDirectory::new("strong-mounts");
    let workspace_root = directory.path().join("workspace");
    let reference_root = directory.path().join("library");
    fs::create_dir(&workspace_root).unwrap();
    fs::create_dir(&reference_root).unwrap();
    let reference_file = reference_root.join("lib.rs");
    fs::write(&reference_file, b"reference-library-content\n").unwrap();
    let references = vec![ReferenceDirectory::open("shared_lib", &reference_root).unwrap()];
    let workspace = workspace(&workspace_root, "reference-directory-process");
    let roots = [&workspace];
    let sources =
        ProcessExecutionSources::new(&roots, &references, workspace.binding().workspace_id());
    let probe = "cat /references/shared_lib/lib.rs; if printf changed >> /references/shared_lib/lib.rs 2>/dev/null; then printf write-allowed\\n; exit 41; else printf write-rejected\\n; fi";
    let foreground_intent = intent(&["/bin/sh", "-c", probe]);

    let foreground = workspace.execute_process_with_sources(
        &foreground_intent,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        &sources,
        |_| {},
    );
    let foreground = match foreground {
        Ok(output) => output,
        Err(ProcessExecutionError::StrongSandboxUnavailable)
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong foreground reference process failed: {error}"),
    };
    assert_reference_read_only(&foreground);

    let background_script =
        format!("{probe}; while [ ! -e /workspace/background-release ]; do /bin/sleep 0.01; done");
    let background_intent = intent(&["/bin/sh", "-c", &background_script]);
    let background = workspace
        .start_background_process_with_sources(
            &background_intent,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            &sources,
            None,
        )
        .unwrap_or_else(|error| panic!("Strong background reference process failed: {error}"));
    fs::write(workspace_root.join("background-release"), b"release\n").unwrap();
    let background = background.join().expect("background process exits");
    assert_reference_read_only(&background);

    let terminal_script =
        format!("{probe}; while [ ! -e /workspace/pty-release ]; do /bin/sleep 0.01; done");
    let terminal_intent = intent(&["/bin/sh", "-c", &terminal_script]);
    let terminal = workspace
        .start_background_terminal_process_with_sources(
            &terminal_intent,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            &sources,
        )
        .unwrap_or_else(|error| panic!("Strong PTY reference process failed: {error}"));
    fs::write(workspace_root.join("pty-release"), b"release\n").unwrap();
    let terminal = terminal.join().expect("PTY process exits");
    assert_reference_read_only(&terminal);
    assert_eq!(
        fs::read(reference_file).unwrap(),
        b"reference-library-content\n"
    );
}

#[test]
fn background_terminal_callback_precedes_complete_for_exit_and_stop() {
    for cancel in [false, true] {
        let directory = TestDirectory::new("terminal-callback");
        let workspace = workspace(directory.path(), "terminal-callback");
        let roots = [&workspace];
        let sources = ProcessExecutionSources::new(&roots, &[], workspace.binding().workspace_id());
        let mut planned = intent(&[
            "/bin/sh",
            "-c",
            "printf before; : > /workspace/callback-started; while [ ! -e /workspace/callback-release ]; do /bin/sleep 0.01; done; printf after; exit 7",
        ]);
        planned.timeout = Duration::from_secs(15);
        let callback_count = Arc::new(AtomicUsize::new(0));
        let worker_callback_count = Arc::clone(&callback_count);
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let handle = match workspace.start_background_process_with_sources(
            &planned,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            &sources,
            Some(Box::new(move |output| {
                entered_sender.send(output.clone()).unwrap();
                release_receiver
                    .recv_timeout(Duration::from_secs(10))
                    .expect("terminal callback is released");
                worker_callback_count.fetch_add(1, Ordering::SeqCst);
            })),
        ) {
            Ok(handle) => Arc::new(handle),
            Err(ProcessExecutionError::BackgroundStartupFailed { detail })
                if detail.contains("Strong bubblewrap enforcement is unavailable")
                    && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
            {
                eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
                return;
            }
            Err(error) => panic!("Strong background process failed: {error}"),
        };
        let start_deadline = Instant::now() + Duration::from_secs(5);
        while !directory.path().join("callback-started").exists() {
            assert!(Instant::now() < start_deadline, "command did not start");
            thread::sleep(Duration::from_millis(5));
        }
        let stop_worker = if cancel {
            let handle = Arc::clone(&handle);
            Some(thread::spawn(move || handle.stop().expect("stop succeeds")))
        } else {
            fs::write(directory.path().join("callback-release"), b"").unwrap();
            None
        };
        let callback_output = entered_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("terminal callback starts");
        let expected_termination = if cancel {
            ProcessTermination::Cancelled
        } else {
            ProcessTermination::Exited { code: Some(7) }
        };
        assert_eq!(callback_output.termination(), expected_termination);
        assert_eq!(
            callback_output.stdout().bytes(),
            if cancel {
                b"before".as_slice()
            } else {
                b"beforeafter".as_slice()
            }
        );
        let snapshot = handle.snapshot();
        assert!(!snapshot.complete);
        assert_eq!(snapshot.termination, None);
        assert_eq!(callback_count.load(Ordering::SeqCst), 0);

        let joining_handle = Arc::clone(&handle);
        let (joined_sender, joined_receiver) = mpsc::channel();
        let join_worker = thread::spawn(move || {
            let output = joining_handle.join().expect("join succeeds");
            joined_sender.send(output).unwrap();
        });
        assert!(matches!(
            joined_receiver.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release_sender.send(()).unwrap();
        let complete_deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_complete() {
            assert!(
                Instant::now() < complete_deadline,
                "completion was not published"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(callback_count.load(Ordering::SeqCst), 1);
        let joined = joined_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("join observes the terminal output");
        join_worker.join().unwrap();
        assert_eq!(joined, callback_output);
        if let Some(stop_worker) = stop_worker {
            assert_eq!(stop_worker.join().unwrap(), joined);
        }
        let final_snapshot = handle.snapshot();
        assert!(final_snapshot.complete);
        assert_eq!(final_snapshot.termination, Some(expected_termination));
        assert_eq!(handle.stop().unwrap(), joined);
        assert_eq!(handle.join().unwrap(), joined);
        assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn background_terminal_callback_is_not_called_before_start() {
    let directory = TestDirectory::new("terminal-callback-cancelled");
    let workspace = workspace(directory.path(), "terminal-callback-cancelled");
    let roots = [&workspace];
    let sources = ProcessExecutionSources::new(&roots, &[], workspace.binding().workspace_id());
    let callback_count = Arc::new(AtomicUsize::new(0));
    let worker_callback_count = Arc::clone(&callback_count);
    let cancellation = ProcessCancellation::default();
    cancellation.cancel();
    let result = workspace.start_background_process_with_sources(
        &intent(&[
            "/bin/sh",
            "-c",
            "printf spawned > /workspace/callback-spawned",
        ]),
        ProcessSandboxLevel::Strong,
        &cancellation,
        &sources,
        Some(Box::new(move |_| {
            worker_callback_count.fetch_add(1, Ordering::SeqCst);
        })),
    );
    assert!(matches!(
        result,
        Err(ProcessExecutionError::CancelledBeforeStart)
    ));
    assert!(!directory.path().join("callback-spawned").exists());
    assert_eq!(callback_count.load(Ordering::SeqCst), 0);
}

fn assert_reference_read_only(output: &ProcessOutput) {
    let stdout = output.stdout().bytes();
    assert!(
        stdout
            .windows(b"reference-library-content".len())
            .any(|window| window == b"reference-library-content"),
        "reference content was not visible: {}",
        String::from_utf8_lossy(stdout)
    );
    assert!(
        stdout
            .windows(b"write-rejected".len())
            .any(|window| window == b"write-rejected"),
        "reference mount accepted or failed to exercise a write: {}",
        String::from_utf8_lossy(stdout)
    );
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
}
