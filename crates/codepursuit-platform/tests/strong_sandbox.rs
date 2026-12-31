use codepursuit_core::{IntentDigest, WorkspaceRelativePathV1};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessCaptureEnd, ProcessExecutionError,
    ProcessExecutionSources, ProcessFilesystemScope, ProcessIntent, ProcessNetworkPolicy,
    ProcessOutput, ProcessOutputStream, ProcessPreviewCapability, ProcessSandboxLevel,
    ProcessStdin, ProcessTermination, ProcessToolchains,
};
use codepursuit_protocol::WorkspaceId;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-strong-sandbox-{label}-{}-{}",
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

fn intent(argv: &[&str], filesystem: ProcessFilesystemScope) -> ProcessIntent {
    ProcessIntent {
        intent_digest: IntentDigest::new("sha256:strong-sandbox-test".to_owned()).unwrap(),
        argv: argv.iter().map(|value| (*value).to_owned()).collect(),
        cwd: None,
        environment: BTreeMap::new(),
        stdin: ProcessStdin::Null,
        capture_limit_bytes: 4096,
        timeout: Duration::from_secs(3),
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: filesystem,
    }
}

fn strong_or_skip(result: Result<ProcessOutput, ProcessExecutionError>) -> Option<ProcessOutput> {
    match result {
        Ok(output) => Some(output),
        Err(ProcessExecutionError::StrongSandboxUnavailable)
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            None
        }
        Err(error) => panic!("Strong sandbox execution failed: {error}"),
    }
}

#[test]
fn selected_strong_roots_keep_distinct_mounts_and_cwd_identity() {
    let directory = TestDirectory::new("selected-roots");
    let primary_root = directory.path().join("primary");
    let linked_root = directory.path().join("billing");
    fs::create_dir(&primary_root).unwrap();
    fs::create_dir(&linked_root).unwrap();
    fs::write(primary_root.join("same.txt"), b"primary\n").unwrap();
    fs::write(linked_root.join("same.txt"), b"linked\n").unwrap();
    let primary = workspace(&primary_root, "n22-primary");
    let linked = workspace(&linked_root, "billing");
    let selected_roots = [&linked, &primary];
    let sources =
        ProcessExecutionSources::new(&selected_roots, &[], linked.binding().workspace_id());
    let output = strong_or_skip(primary.execute_process_with_sources(
        &intent(
            &[
                "/bin/sh",
                "-c",
                "pwd; cat same.txt; printf linked-write > linked-result.txt; cd /workspace; cat same.txt; printf primary-write > primary-result.txt",
            ],
            ProcessFilesystemScope::WorkspaceReadWrite,
        ),
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        &sources,
        |_| {},
    ));
    let Some(output) = output else {
        return;
    };
    let stdout = String::from_utf8_lossy(output.stdout().bytes());
    assert!(stdout.contains("/workspaces/billing\n"), "{stdout}");
    assert!(stdout.contains("linked\n"), "{stdout}");
    assert!(stdout.contains("primary\n"), "{stdout}");
    assert_eq!(
        fs::read(linked_root.join("linked-result.txt")).unwrap(),
        b"linked-write"
    );
    assert_eq!(
        fs::read(primary_root.join("primary-result.txt")).unwrap(),
        b"primary-write"
    );

    let linked_only = [&linked];
    let linked_only_sources =
        ProcessExecutionSources::new(&linked_only, &[], linked.binding().workspace_id());
    let output = strong_or_skip(primary.execute_process_with_sources(
        &intent(
            &[
                "/bin/sh",
                "-c",
                "test ! -e /workspace; cat same.txt; printf linked-only > linked-only-result.txt",
            ],
            ProcessFilesystemScope::WorkspaceReadWrite,
        ),
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        &linked_only_sources,
        |_| {},
    ));
    let Some(output) = output else {
        return;
    };
    assert!(String::from_utf8_lossy(output.stdout().bytes()).contains("linked\n"));
    assert_eq!(
        fs::read(linked_root.join("linked-only-result.txt")).unwrap(),
        b"linked-only"
    );
}

#[test]
fn background_strong_supervisor_waits_for_readiness_and_reaps_group() {
    let directory = TestDirectory::new("background-supervisor");
    let workspace = workspace(directory.path(), "workspace-background-supervisor");
    let intent = ProcessIntent {
        timeout: Duration::from_secs(3),
        ..intent(
            &[
                "/bin/sh",
                "-c",
                "(/bin/sh -c 'printf started > /workspace/background-started; while [ ! -e /workspace/background-release ]; do /bin/sleep 0.01; done; printf leaked > /workspace/background-marker' >/dev/null 2>&1) & wait",
            ],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    assert!(!handle.snapshot().complete);
    let start_deadline = Instant::now() + Duration::from_secs(2);
    while !directory.path().join("background-started").exists() && Instant::now() < start_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        directory.path().join("background-started").exists(),
        "the sandbox command must have started before stop is requested"
    );
    let output = handle.stop().expect("background process is reaped");
    assert_eq!(output.termination(), ProcessTermination::Cancelled);
    fs::write(directory.path().join("background-release"), b"").unwrap();
    let marker_deadline = Instant::now() + Duration::from_secs(1);
    while !directory.path().join("background-marker").exists() && Instant::now() < marker_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!directory.path().join("background-marker").exists());
}

#[test]
fn background_zero_deadline_runs_until_stopped_and_reaped() {
    let directory = TestDirectory::new("background-no-deadline");
    let workspace = workspace(directory.path(), "workspace-background-no-deadline");
    let intent = ProcessIntent {
        timeout: Duration::ZERO,
        ..intent(
            &["/bin/sh", "-c", "printf ready; exec /bin/sleep 30"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    thread::sleep(Duration::from_millis(100));
    assert!(
        !handle.snapshot().complete,
        "a zero runtime deadline must not expire during startup or supervision"
    );
    let output = handle
        .stop()
        .expect("stop waits until the process group is reaped");
    assert_eq!(output.termination(), ProcessTermination::Cancelled);
    assert!(handle.snapshot().complete);
}

#[test]
fn background_preview_start_reports_early_exit_before_readiness() {
    let directory = TestDirectory::new("background-preview-early-exit");
    let workspace = workspace(directory.path(), "workspace-background-preview-early-exit");
    let preview = ProcessPreviewCapability::background_application(
        4173,
        fs::File::open(directory.path()).unwrap(),
        directory.path().to_owned(),
    )
    .unwrap();
    let cancellation = ProcessCancellation::default();
    let result = workspace.start_background_preview_process(
        &intent(
            &["/codepursuit-n24-preview-test-command-does-not-exist"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        ),
        ProcessSandboxLevel::Strong,
        &cancellation,
        &preview,
    );

    match result {
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
        }
        Err(ProcessExecutionError::BackgroundStartupFailed { detail }) => {
            assert!(
                detail.contains("exited before readiness")
                    || detail.contains("closed before readiness"),
                "early exit should be reported as a readiness failure: {detail}"
            );
            assert!(
                !detail.contains("Strong bubblewrap enforcement is unavailable"),
                "an application or relay exit must not be reported as a Strong sandbox failure"
            );
        }
        Err(error) => panic!("unexpected preview startup error: {error}"),
        Ok(handle) => {
            let _ = handle.stop();
            panic!("preview process unexpectedly became ready")
        }
    }
}

#[test]
fn background_finite_deadline_still_times_out() {
    let directory = TestDirectory::new("background-finite-deadline");
    let workspace = workspace(directory.path(), "workspace-background-finite-deadline");
    let intent = ProcessIntent {
        timeout: Duration::from_millis(500),
        ..intent(
            &["/bin/sh", "-c", "exec /bin/sleep 30"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    let output = handle.join().expect("timed-out process is reaped");
    assert_eq!(output.termination(), ProcessTermination::TimedOut);
}

#[test]
fn background_start_honors_cancellation_before_spawn() {
    let directory = TestDirectory::new("background-cancel-before-spawn");
    let workspace = workspace(directory.path(), "workspace-background-cancel-before-spawn");
    let intent = ProcessIntent {
        timeout: Duration::from_secs(3),
        ..intent(
            &[
                "/bin/sh",
                "-c",
                "printf spawned > /workspace/background-cancel-marker",
            ],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    cancellation.cancel();
    let result =
        workspace.start_background_process(&intent, ProcessSandboxLevel::Strong, &cancellation);
    match result {
        Err(ProcessExecutionError::CancelledBeforeStart) => {}
        Err(ProcessExecutionError::BackgroundStartFailed { detail }) => {
            assert!(detail.contains("cancelled"));
        }
        Err(error) => panic!("unexpected cancellation error: {error}"),
        Ok(handle) => panic!(
            "cancelled background process unexpectedly started: {:?}",
            handle.snapshot()
        ),
    }
    assert!(!directory.path().join("background-cancel-marker").exists());
}

#[test]
fn background_rejects_guarded_supervision_without_spawning() {
    let directory = TestDirectory::new("background-guarded-rejected");
    let workspace = workspace(directory.path(), "workspace-background-guarded-rejected");
    let cancellation = ProcessCancellation::default();
    let result = workspace.start_background_process(
        &intent(&["/bin/true"], ProcessFilesystemScope::WorkspaceReadWrite),
        ProcessSandboxLevel::Guarded,
        &cancellation,
    );
    assert!(matches!(
        result,
        Err(ProcessExecutionError::BackgroundRequiresStrong)
    ));
}

#[test]
fn background_snapshot_publishes_output_before_exit() {
    let directory = TestDirectory::new("background-live-output");
    let workspace = workspace(directory.path(), "workspace-background-live-output");
    let intent = ProcessIntent {
        timeout: Duration::from_secs(3),
        ..intent(
            &["/bin/sh", "-c", "printf first; sleep 1; printf second"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    thread::sleep(Duration::from_millis(100));
    let snapshot = handle.snapshot();
    assert!(!snapshot.complete);
    assert!(
        snapshot
            .stdout
            .bytes()
            .windows(5)
            .any(|bytes| bytes == b"first")
    );
    let output = handle.stop().expect("background process is reaped");
    assert_eq!(output.termination(), ProcessTermination::Cancelled);
}

#[test]
fn background_terminal_output_is_emitted_once_after_live_capture() {
    let directory = TestDirectory::new("background-terminal-output");
    let workspace = workspace(directory.path(), "workspace-background-terminal-output");
    let intent = ProcessIntent {
        capture_limit_bytes: 256,
        timeout: Duration::from_secs(3),
        ..intent(
            &["/bin/sh", "-c", "printf first; sleep 0.1; printf second"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    let output = handle.join().expect("background process is reaped");
    assert_eq!(output.stdout().bytes(), b"firstsecond");
    assert_eq!(output.stdout().omitted_bytes(), 0);
}

#[test]
fn background_terminal_output_preserves_actual_bounded_total() {
    let directory = TestDirectory::new("background-terminal-bounded-output");
    let workspace = workspace(
        directory.path(),
        "workspace-background-terminal-bounded-output",
    );
    let emitted = format!("HEAD{}TAIL", "x".repeat(248));
    assert_eq!(emitted.len(), 256);
    let command = format!("printf '{}'; sleep 0.1", emitted);
    let intent = ProcessIntent {
        capture_limit_bytes: 64,
        timeout: Duration::from_secs(3),
        ..intent(
            &["/bin/sh", "-c", &command],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    let output = handle.join().expect("background process is reaped");
    assert_eq!(output.stdout().bytes().len(), 64);
    assert_eq!(output.stdout().head_bytes(), &emitted.as_bytes()[..32]);
    assert_eq!(output.stdout().tail_bytes(), &emitted.as_bytes()[224..]);
    assert_eq!(output.stdout().omitted_bytes(), 192);
}

#[test]
fn background_preserves_nonzero_exit_code() {
    let directory = TestDirectory::new("background-exit-code");
    let workspace = workspace(directory.path(), "workspace-background-exit-code");
    let intent = ProcessIntent {
        timeout: Duration::from_secs(3),
        ..intent(
            &["/bin/sh", "-c", "sleep 0.1; exit 7"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(handle) => handle,
        Err(ProcessExecutionError::BackgroundStartupFailed { detail })
            if detail.contains("Strong bubblewrap enforcement is unavailable")
                && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong background process failed: {error}"),
    };
    let output = handle.join().expect("background process is reaped");
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(7) }
    );
}

#[test]
fn background_concurrent_stop_and_join_share_terminal_result() {
    let directory = TestDirectory::new("background-concurrent-join");
    let workspace = workspace(directory.path(), "workspace-background-concurrent-join");
    let intent = ProcessIntent {
        timeout: Duration::from_secs(3),
        ..intent(
            &["/bin/sh", "-c", "sleep 1"],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let cancellation = ProcessCancellation::default();
    let handle = match workspace.start_background_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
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
    let join_handle = Arc::clone(&handle);
    let joined = thread::spawn(move || join_handle.join().expect("join is terminal"));
    let stopped = handle.stop().expect("stop is terminal");
    let joined = joined.join().expect("join worker completed");
    assert_eq!(stopped.termination(), ProcessTermination::Cancelled);
    assert_eq!(joined.termination(), ProcessTermination::Cancelled);
}

#[test]
fn default_process_environment_has_a_private_writable_home() {
    let directory = TestDirectory::new("default-home");
    let workspace = workspace(directory.path(), "workspace-default-home");
    let mut planned = intent(
        &[
            "/usr/bin/python3",
            "-c",
            "from pathlib import Path; home = Path.home(); assert str(home) == '/tmp/codepursuit-home'; cache = home / '.cache'; cache.mkdir(); (cache / 'entry').write_text('local'); assert not Path('/etc/passwd').exists()",
        ],
        ProcessFilesystemScope::WorkspaceReadOnly,
    );
    planned.environment = workspace.process_environment();
    let Some(output) = strong_or_skip(workspace.execute_process(
        &planned,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    )) else {
        return;
    };
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) },
        "{}",
        String::from_utf8_lossy(output.stderr().bytes())
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn strong_sandbox_enforces_filesystem_network_environment_and_rlimit() {
    let directory = TestDirectory::new("boundaries");
    let outside = TestDirectory::new("host-secret");
    fs::write(directory.path().join("visible"), b"workspace-visible").unwrap();
    let host_secret = outside.path().join("secret");
    fs::write(&host_secret, b"host-secret").unwrap();
    let workspace = workspace(directory.path(), "workspace-strong-boundaries");

    let readonly = intent(
        &[
            "/bin/sh",
            "-c",
            "test -r /workspace/visible; test ! -e \"$1\"; test ! -e /etc/passwd; ! /usr/bin/printf changed > /workspace/visible",
            "codepursuit-strong-test",
            host_secret.to_str().unwrap(),
        ],
        ProcessFilesystemScope::WorkspaceReadOnly,
    );
    let planned = workspace
        .process_sandbox_plan(&readonly, ProcessSandboxLevel::Strong)
        .unwrap();
    assert_eq!(planned.intent_digest(), &readonly.intent_digest);
    assert_eq!(planned.requested_level(), ProcessSandboxLevel::Strong);
    assert_eq!(planned.workspace_mount_path(), Some("/workspace"));
    assert_eq!(planned.max_open_files(), Some(256));
    let Some(output) = strong_or_skip(workspace.execute_process(
        &readonly,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    )) else {
        return;
    };
    assert_eq!(output.effective_level(), ProcessSandboxLevel::Strong);
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) },
        "{}",
        String::from_utf8_lossy(output.stderr().bytes())
    );
    assert_eq!(
        fs::read(directory.path().join("visible")).unwrap(),
        b"workspace-visible"
    );

    let writable = intent(
        &[
            "/bin/sh",
            "-c",
            "/usr/bin/printf written > /workspace/written",
        ],
        ProcessFilesystemScope::WorkspaceReadWrite,
    );
    let output = workspace
        .execute_process(
            &writable,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.effective_level(), ProcessSandboxLevel::Strong);
    assert_eq!(
        fs::read(directory.path().join("written")).unwrap(),
        b"written"
    );

    let mut environment = BTreeMap::new();
    environment.insert(
        "CODEPURSUIT_VISIBLE".to_owned(),
        "visible-canary".to_owned(),
    );
    let environment_intent = ProcessIntent {
        environment,
        ..intent(&["/usr/bin/env"], ProcessFilesystemScope::None)
    };
    let output = workspace
        .execute_process(
            &environment_intent,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(
        output.stdout().bytes(),
        b"CODEPURSUIT_VISIBLE=visible-canary\n"
    );

    let stdin = b"literal $(stdin)\n\0bytes".to_vec();
    let output = workspace
        .execute_process(
            &ProcessIntent {
                stdin: ProcessStdin::Bytes(stdin.clone()),
                ..intent(&["/usr/bin/cat"], ProcessFilesystemScope::None)
            },
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.stdout().bytes(), stdin);

    let network_script = "import socket\nnames = {name for _, name in socket.if_nameindex()}\nassert names <= {'lo'}, names\ns = socket.socket()\ns.settimeout(0.1)\ntry:\n    s.connect(('1.1.1.1', 53))\nexcept OSError:\n    print(','.join(sorted(names)))\nelse:\n    raise AssertionError('host network connection succeeded')";
    let output = workspace
        .execute_process(
            &intent(
                &["/usr/bin/python3", "-c", network_script],
                ProcessFilesystemScope::None,
            ),
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
    assert_eq!(output.stdout().bytes(), b"lo\n");

    let rlimit_script = "handles = []\ntry:\n    while True:\n        handles.append(open('/dev/null', 'rb'))\nexcept OSError:\n    print(len(handles))";
    let output = workspace
        .execute_process(
            &intent(
                &["/usr/bin/python3", "-c", rlimit_script],
                ProcessFilesystemScope::None,
            ),
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    let opened: u64 = std::str::from_utf8(output.stdout().bytes())
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(opened < 256, "RLIMIT_NOFILE was not enforced: {opened}");
}

#[test]
fn strong_output_callback_hides_readiness_sentinel() {
    let directory = TestDirectory::new("streaming-output");
    let workspace = workspace(directory.path(), "workspace-strong-streaming-output");
    let streamed_stdout = Arc::new(Mutex::new(Vec::new()));
    let callback_stdout = Arc::clone(&streamed_stdout);
    let mut output_intent = intent(&["/usr/bin/printf", "abcdef"], ProcessFilesystemScope::None);
    output_intent.capture_limit_bytes = 4;

    let Some(output) = strong_or_skip(workspace.execute_process(
        &output_intent,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        move |chunk| {
            if chunk.stream == ProcessOutputStream::Stdout {
                callback_stdout
                    .lock()
                    .unwrap()
                    .extend_from_slice(&chunk.bytes);
            }
        },
    )) else {
        return;
    };

    let streamed_stdout = streamed_stdout.lock().unwrap();
    assert_eq!(streamed_stdout.as_slice(), b"abcdef");
    assert!(
        !streamed_stdout
            .windows(b"CODEPURSUIT_STRONG_READY_V1\n".len())
            .any(|bytes| bytes == b"CODEPURSUIT_STRONG_READY_V1\n")
    );
    assert_eq!(output.stdout().bytes(), b"abef");
    assert_eq!(output.stdout().head_bytes(), b"ab");
    assert_eq!(output.stdout().tail_bytes(), b"ef");
    assert_eq!(output.stdout().omitted_bytes(), 2);
}

#[test]
fn strong_foreground_preserves_nonzero_exit_and_byte_stdin() {
    let directory = TestDirectory::new("foreground-nonzero-stdin");
    let workspace = workspace(
        directory.path(),
        "workspace-strong-foreground-nonzero-stdin",
    );
    let output = strong_or_skip(workspace.execute_process(
        &ProcessIntent {
            stdin: ProcessStdin::Bytes(b"metadata\n".to_vec()),
            ..intent(
                &[
                    "/bin/sh",
                    "-c",
                    "IFS= read -r value; printf '%s' \"$value\"; printf error >&2; exit 7",
                ],
                ProcessFilesystemScope::None,
            )
        },
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    ));
    let Some(output) = output else { return };
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(7) }
    );
    assert_eq!(output.stdout().bytes(), b"metadata");
    assert_eq!(output.stderr().bytes(), b"error");
    assert_eq!(output.stdout_capture_end(), ProcessCaptureEnd::Eof);
    assert_eq!(output.stderr_capture_end(), ProcessCaptureEnd::Eof);
}

#[test]
fn strong_sandbox_rejects_host_network_and_stops_descendants() {
    let directory = TestDirectory::new("process-tree");
    let workspace = workspace(directory.path(), "workspace-strong-process-tree");
    let mut unsupported = intent(&["/usr/bin/true"], ProcessFilesystemScope::None);
    unsupported.requested_network = ProcessNetworkPolicy::Host;
    assert!(matches!(
        workspace.process_sandbox_plan(&unsupported, ProcessSandboxLevel::Strong),
        Err(ProcessExecutionError::StrongNetworkPolicyUnsupported)
    ));

    let timed = ProcessIntent {
        timeout: Duration::from_millis(150),
        ..intent(
            &[
                "/bin/sh",
                "-c",
                "(/bin/sleep 0.5; /usr/bin/printf leaked > /workspace/marker) & wait",
            ],
            ProcessFilesystemScope::WorkspaceReadWrite,
        )
    };
    let Some(output) = strong_or_skip(workspace.execute_process(
        &timed,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    )) else {
        return;
    };
    assert_eq!(output.effective_level(), ProcessSandboxLevel::Strong);
    assert_eq!(
        output.termination(),
        ProcessTermination::TimedOut,
        "{}",
        String::from_utf8_lossy(output.stderr().bytes())
    );
    thread::sleep(Duration::from_millis(550));
    assert!(!directory.path().join("marker").exists());
}

#[test]
fn strong_sandbox_mounts_configured_toolchains_read_only() {
    let directory = TestDirectory::new("toolchain-mounts");
    let rust = directory.path().join("rust");
    let node = directory.path().join("node");
    let cargo_registry = directory.path().join("registry");
    fs::create_dir(&rust).unwrap();
    fs::create_dir(&node).unwrap();
    fs::create_dir(&cargo_registry).unwrap();
    fs::write(rust.join("marker"), b"rust-root").unwrap();
    fs::write(node.join("marker"), b"node-root").unwrap();
    fs::write(cargo_registry.join("marker"), b"registry-root").unwrap();

    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let mut workspace = workspace(&workspace_root, "workspace-strong-toolchains");
    workspace
        .set_process_toolchains(
            ProcessToolchains::open(Some(&rust), Some(&node), Some(&cargo_registry)).unwrap(),
        )
        .unwrap();
    let output = workspace.execute_process(
        &ProcessIntent {
            argv: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                r#"
set -eu
test "$(/usr/bin/cat /toolchains/rust/marker)" = rust-root
test "$(/usr/bin/cat /toolchains/node/marker)" = node-root
test "$(/usr/bin/cat /tmp/codepursuit-cargo-home/registry/marker)" = registry-root
if /bin/sh -c 'printf changed > /toolchains/rust/marker'; then exit 1; fi
if /bin/sh -c 'printf changed > /toolchains/node/marker'; then exit 1; fi
if /bin/sh -c 'printf changed > /tmp/codepursuit-cargo-home/registry/marker'; then exit 1; fi
test "$PATH" = /toolchains/rust/bin:/toolchains/node/bin:/usr/local/bin:/usr/bin:/bin
test "$LD_LIBRARY_PATH" = /toolchains/rust/lib
test "$HOME" = /tmp/codepursuit-home
test "$CARGO_HOME" = /tmp/codepursuit-cargo-home
test "$CARGO_NET_OFFLINE" = true
! test -e /home
"#
                .to_owned(),
            ],
            environment: workspace.process_environment(),
            ..intent(&["/bin/true"], ProcessFilesystemScope::None)
        },
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    );
    let Some(output) = strong_or_skip(output) else {
        return;
    };
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) },
        "{}",
        String::from_utf8_lossy(output.stderr().bytes())
    );
    assert_eq!(fs::read(rust.join("marker")).unwrap(), b"rust-root");
    assert_eq!(fs::read(node.join("marker")).unwrap(), b"node-root");
    assert_eq!(
        fs::read(cargo_registry.join("marker")).unwrap(),
        b"registry-root"
    );
}

#[test]
fn strong_rejects_toolchain_write_alias_through_selected_linked_workspace() {
    let directory = TestDirectory::new("linked-toolchain-write-alias");
    let primary_root = directory.path().join("primary");
    let linked_root = directory.path().join("linked");
    let node_root = linked_root.join("toolchains/node");
    fs::create_dir_all(&primary_root).unwrap();
    fs::create_dir_all(&node_root).unwrap();
    let marker = node_root.join("marker");
    fs::write(&marker, b"protected-toolchain").unwrap();

    let mut primary = workspace(&primary_root, "n22-primary-toolchain-alias");
    primary
        .set_process_toolchains(ProcessToolchains::open(None, Some(&node_root), None).unwrap())
        .unwrap();
    let linked = workspace(&linked_root, "linked-toolchain-alias");
    let roots = [&primary, &linked];
    let sources = ProcessExecutionSources::new(&roots, &[], linked.binding().workspace_id());
    let result = primary.execute_process_with_sources(
        &intent(
            &[
                "/bin/sh",
                "-c",
                "test \"$(/usr/bin/cat /toolchains/node/marker)\" = protected-toolchain; printf alias-overwrite > /workspaces/linked-toolchain-alias/toolchains/node/marker",
            ],
            ProcessFilesystemScope::WorkspaceReadWrite,
        ),
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        &sources,
        |_| {},
    );

    match result {
        Err(ProcessExecutionError::ToolchainWorkspaceOverlap { name: "node", .. }) => {}
        Err(error) => panic!("unexpected linked toolchain overlap error: {error}"),
        Ok(_) => panic!("overlapping toolchain source was allowed to spawn"),
    }
    assert_eq!(fs::read(marker).unwrap(), b"protected-toolchain");
}

#[test]
fn strong_sandbox_runs_explicit_rust_and_node_toolchains_offline() {
    let (Some(rust), Some(node)) = (
        std::env::var_os("CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT").map(PathBuf::from),
        std::env::var_os("CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT").map(PathBuf::from),
    ) else {
        let message = "set CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT and CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT for host toolchain validation";
        assert!(
            std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none(),
            "CODEPURSUIT_REQUIRE_STRONG_SANDBOX is set. Please {message}"
        );
        eprintln!("SKIP: {message}");
        return;
    };
    for binary in [
        rust.join("bin/cargo"),
        rust.join("bin/rustc"),
        node.join("bin/node"),
        node.join("bin/npm"),
    ] {
        assert!(
            binary.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }),
            "missing executable in configured toolchain: {binary:?}"
        );
    }
    let cargo_registry = std::env::var_os("CODEPURSUIT_TEST_CARGO_REGISTRY").map(PathBuf::from);
    if !rust.is_dir()
        || !node.is_dir()
        || cargo_registry.as_ref().is_some_and(|path| !path.is_dir())
    {
        panic!("configured host toolchain validation paths must be directories");
    }

    let directory = TestDirectory::new("host-toolchains");
    let rust_project = directory.path().join("rust-project");
    let rust_source = rust_project.join("src");
    fs::create_dir_all(&rust_source).unwrap();
    let rust_dependencies = if cargo_registry.is_some() {
        "\n[dependencies]\nserde = { version = \"1.0.229\", features = [\"derive\"] }\n"
    } else {
        ""
    };
    fs::write(
        rust_project.join("Cargo.toml"),
        format!(
            "[package]\nname = \"codepursuit-host-toolchain\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{rust_dependencies}"
        ),
    )
    .unwrap();
    let rust_source_contents = if cargo_registry.is_some() {
        "use serde::Serialize;\n\n#[derive(Serialize)]\nstruct OfflineCacheCanary<'a> {\n    value: &'a str,\n}\n\n#[test]\nfn offline_cached_dependency_test() {\n    let canary = OfflineCacheCanary { value: \"serde-cache-ok\" };\n    assert_eq!(canary.value, \"serde-cache-ok\");\n}\n"
    } else {
        "#[test]\nfn offline_toolchain_test() {}\n"
    };
    fs::write(rust_source.join("lib.rs"), rust_source_contents).unwrap();

    let node_project = directory.path().join("node-project");
    fs::create_dir(&node_project).unwrap();
    fs::write(
        node_project.join("package.json"),
        r#"{"name":"codepursuit-host-toolchain","private":true,"scripts":{"test":"node test.js"}}"#,
    )
    .unwrap();
    fs::write(
        node_project.join("test.js"),
        "console.log('offline-node-test-ok')\n",
    )
    .unwrap();

    let mut workspace = workspace(directory.path(), "workspace-strong-host-toolchains");
    workspace
        .set_process_toolchains(
            ProcessToolchains::open(Some(&rust), Some(&node), cargo_registry.as_deref()).unwrap(),
        )
        .unwrap();
    let rust_output = workspace.execute_process(
        &ProcessIntent {
            argv: vec![
                "cargo".to_owned(),
                "test".to_owned(),
                "--offline".to_owned(),
                "--manifest-path".to_owned(),
                "/workspace/rust-project/Cargo.toml".to_owned(),
            ],
            cwd: Some(WorkspaceRelativePathV1::new("rust-project").unwrap()),
            environment: workspace.process_environment(),
            capture_limit_bytes: 16 * 1024,
            timeout: Duration::from_secs(30),
            requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
            ..intent(&["/bin/true"], ProcessFilesystemScope::None)
        },
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    );
    let Some(rust_output) = strong_or_skip(rust_output) else {
        return;
    };
    assert_eq!(
        rust_output.termination(),
        ProcessTermination::Exited { code: Some(0) },
        "{}",
        String::from_utf8_lossy(rust_output.stderr().bytes())
    );
    assert!(
        rust_output
            .stdout()
            .bytes()
            .windows(b"test result: ok".len())
            .any(|bytes| bytes == b"test result: ok")
    );

    let node_output = workspace.execute_process(
        &ProcessIntent {
            argv: vec![
                "npm".to_owned(),
                "test".to_owned(),
                "--offline".to_owned(),
                "--no-audit".to_owned(),
                "--no-fund".to_owned(),
            ],
            cwd: Some(WorkspaceRelativePathV1::new("node-project").unwrap()),
            environment: workspace.process_environment(),
            capture_limit_bytes: 16 * 1024,
            timeout: Duration::from_secs(30),
            requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
            ..intent(&["/bin/true"], ProcessFilesystemScope::None)
        },
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    );
    let Some(node_output) = strong_or_skip(node_output) else {
        return;
    };
    assert_eq!(
        node_output.termination(),
        ProcessTermination::Exited { code: Some(0) },
        "{}",
        String::from_utf8_lossy(node_output.stderr().bytes())
    );
    assert!(
        node_output
            .stdout()
            .bytes()
            .windows(b"offline-node-test-ok".len())
            .any(|bytes| bytes == b"offline-node-test-ok")
    );
}

#[test]
fn strong_sandbox_resolves_system_c_compiler_alternative() {
    if !Path::new("/etc/alternatives").is_dir() {
        eprintln!("SKIP: /etc/alternatives is not present on this host");
        return;
    }
    let directory = TestDirectory::new("system-cc");
    let workspace = workspace(directory.path(), "workspace-strong-system-cc");
    let c_intent = ProcessIntent {
        argv: vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            r#"printf '#include <stdio.h>
int main(void) { puts("cc-ok"); }
' | /usr/bin/cc -x c -o /tmp/codepursuit-cc-test - && /tmp/codepursuit-cc-test"#
                .to_owned(),
        ],
        environment: workspace.process_environment(),
        ..intent(&["/bin/true"], ProcessFilesystemScope::None)
    };
    let output = workspace.execute_process(
        &c_intent,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    );
    let Some(output) = strong_or_skip(output) else {
        return;
    };
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) },
        "{}",
        String::from_utf8_lossy(output.stderr().bytes())
    );
    assert_eq!(output.stdout().bytes(), b"cc-ok\n");
}
