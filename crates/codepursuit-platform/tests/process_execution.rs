use codepursuit_core::{IntentDigest, WorkspaceRelativePathV1};
use codepursuit_platform::{
    MAX_PROCESS_STDIN_BYTES, ManagedWorkspace, ProcessCancellation, ProcessCaptureEnd,
    ProcessExecutionError, ProcessExecutionSources, ProcessFilesystemScope, ProcessIntent,
    ProcessNetworkPolicy, ProcessOutputStream, ProcessSandboxLevel, ProcessStdin,
    ProcessTermination, ProcessToolchains, WorkspaceFsError,
};
use codepursuit_protocol::WorkspaceId;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

// Each detached-child case runs in its own test process, so subreaper state cannot affect
// unrelated parallel tests. The guard kills and reaps the real setsid child even on assertion
// failure; a bounded sleep is also retained as a final limit for the reproduction.
struct DetachedChild(PathBuf);

impl Drop for DetachedChild {
    fn drop(&mut self) {
        use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};
        if let Ok(pid) = fs::read_to_string(&self.0)
            && let Ok(raw) = pid.parse()
            && let Some(pid) = Pid::from_raw(raw)
        {
            let _ = kill_process(pid, Signal::KILL);
            let _ = waitpid(Some(pid), WaitOptions::empty());
        }
    }
}

#[test]
fn b08_detached_pipe_lifecycle() {
    const CASE_ENV: &str = "CODEPURSUIT_B08_DETACHED_CASE";
    if let Ok(case) = std::env::var(CASE_ENV) {
        use rustix::process::{Pid, set_child_subreaper};
        set_child_subreaper(Pid::from_raw(1)).unwrap();
        let directory = TestDirectory::new(&format!("b08-{case}"));
        let _child = DetachedChild(directory.path().join("descendant.pid"));
        let workspace = open_workspace(directory.path(), "workspace-b08-detached");
        let script = r#"import os,subprocess,sys,time
case=sys.argv[1]
if case == 'exit-cancel':
    os.symlink(f'/proc/{os.getpid()}', 'leader')
p=subprocess.Popen(['/bin/sleep','1.2'], start_new_session=case != 'same-group',
                   stdin=None if case == 'stdin-exit' else subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL if case in ('cancel', 'stdin-exit') else None,
                   stderr=None if case == 'cancel' else subprocess.DEVNULL)
open('descendant.pid','w').write(str(p.pid))
sys.stdout.buffer.write(b'BEGIN0123456789END'); sys.stdout.flush()
sys.stderr.buffer.write(b'ERR!'); sys.stderr.flush()
if case in ('timeout', 'cancel', 'same-group'): time.sleep(1.5)
"#;
        let cancellation = ProcessCancellation::default();
        let started = Instant::now();
        let cancel_worker = if case == "cancel" || case == "exit-cancel" {
            let cancellation = cancellation.clone();
            let leader = (case == "exit-cancel").then(|| directory.path().join("leader"));
            Some(thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                if let Some(leader) = leader {
                    // The link marks startup. Its target survives exit until try_wait reaps
                    // the leader, so cancellation interrupts the drain even on a slow run.
                    while !leader.is_symlink() || leader.try_exists().unwrap() {
                        assert!(
                            started.elapsed() < Duration::from_millis(700),
                            "exit-cancel did not observe the leader being reaped"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                cancellation.cancel();
            }))
        } else {
            None
        };
        let output = workspace
            .execute_process(
                &ProcessIntent {
                    timeout: if case == "timeout" || case == "same-group" {
                        Duration::from_millis(200)
                    } else if case == "exit-timeout" {
                        Duration::from_millis(150)
                    } else {
                        Duration::from_secs(2)
                    },
                    stdin: if case == "stdin-exit" {
                        ProcessStdin::Bytes(vec![b'x'; MAX_PROCESS_STDIN_BYTES])
                    } else {
                        ProcessStdin::Null
                    },
                    capture_limit_bytes: 10,
                    ..intent(&["/usr/bin/python3", "-c", script, &case])
                },
                ProcessSandboxLevel::Guarded,
                &cancellation,
                |_| {},
            )
            .unwrap();
        let elapsed = started.elapsed();
        if let Some(worker) = cancel_worker {
            worker.join().unwrap();
        }
        eprintln!("b08 {case}: {elapsed:?}");
        assert_eq!(output.stdout().bytes(), b"BEGIN89END");
        assert_eq!(output.stdout().omitted_bytes(), 8);
        assert_eq!(output.stderr().bytes(), b"ERR!");
        assert_eq!(output.stderr().omitted_bytes(), 0);
        assert_eq!(
            output.termination(),
            match case.as_str() {
                "exit" | "exit-cancel" | "exit-timeout" | "stdin-exit" => {
                    ProcessTermination::Exited { code: Some(0) }
                }
                "timeout" | "same-group" => ProcessTermination::TimedOut,
                "cancel" => ProcessTermination::Cancelled,
                _ => unreachable!(),
            }
        );
        let (stdout_end, stderr_end) = match case.as_str() {
            "exit" => (ProcessCaptureEnd::DrainDeadline, ProcessCaptureEnd::Eof),
            "timeout" => (ProcessCaptureEnd::ExecutionDeadline, ProcessCaptureEnd::Eof),
            "cancel" => (ProcessCaptureEnd::Eof, ProcessCaptureEnd::Cancelled),
            "exit-cancel" => (ProcessCaptureEnd::Cancelled, ProcessCaptureEnd::Eof),
            "exit-timeout" => (ProcessCaptureEnd::ExecutionDeadline, ProcessCaptureEnd::Eof),
            "stdin-exit" | "same-group" => (ProcessCaptureEnd::Eof, ProcessCaptureEnd::Eof),
            _ => unreachable!(),
        };
        assert_eq!(output.stdout_capture_end(), stdout_end);
        assert_eq!(output.stderr_capture_end(), stderr_end);
        assert!(
            elapsed < Duration::from_millis(700),
            "{case} took {elapsed:?}"
        );
        return;
    }

    let mut failures = Vec::new();
    for case in [
        "exit",
        "timeout",
        "cancel",
        "exit-cancel",
        "exit-timeout",
        "stdin-exit",
        "same-group",
    ] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "b08_detached_pipe_lifecycle", "--nocapture"])
            .env(CASE_ENV, case)
            .status()
            .unwrap();
        if !status.success() {
            failures.push(case);
        }
    }
    assert!(failures.is_empty(), "detached cases failed: {failures:?}");
}

#[test]
fn b08_continuous_output_remains_fair_and_interruptible() {
    for cancel in [false, true] {
        let directory = TestDirectory::new("b08-continuous-output");
        let workspace = open_workspace(directory.path(), "workspace-b08-continuous-output");
        let script = "import os\nwhile True:\n os.write(1,b'A'*8192)\n os.write(2,b'B'*8192)";
        let cancellation = ProcessCancellation::default();
        let canceller = cancel.then(|| {
            let cancellation = cancellation.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                cancellation.cancel();
            })
        });
        let counts = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let callback_counts = Arc::clone(&counts);
        let started = Instant::now();
        let output = workspace
            .execute_process(
                &ProcessIntent {
                    timeout: if cancel {
                        Duration::from_secs(2)
                    } else {
                        Duration::from_millis(200)
                    },
                    capture_limit_bytes: 64,
                    ..intent(&["/usr/bin/python3", "-c", script])
                },
                ProcessSandboxLevel::Guarded,
                &cancellation,
                move |chunk| {
                    let index = usize::from(chunk.stream == ProcessOutputStream::Stderr);
                    callback_counts[index].fetch_add(chunk.bytes.len() as u64, Ordering::Relaxed);
                },
            )
            .unwrap();
        if let Some(canceller) = canceller {
            canceller.join().unwrap();
        }
        assert!(started.elapsed() < Duration::from_millis(700));
        assert_eq!(
            output.termination(),
            if cancel {
                ProcessTermination::Cancelled
            } else {
                ProcessTermination::TimedOut
            }
        );
        assert_eq!(output.stdout_capture_end(), ProcessCaptureEnd::Eof);
        assert_eq!(output.stderr_capture_end(), ProcessCaptureEnd::Eof);
        for (index, (stream, byte)) in [(output.stdout(), b'A'), (output.stderr(), b'B')]
            .into_iter()
            .enumerate()
        {
            let count = counts[index].load(Ordering::Relaxed) as usize;
            assert!(
                count > 64 * 1024,
                "stream {index} made insufficient progress: {count}"
            );
            assert_eq!(stream.bytes(), vec![byte; 64]);
            assert_eq!(stream.omitted_bytes(), count - stream.bytes().len());
        }
    }
}

#[test]
fn b08_active_io_is_not_throttled_by_the_idle_interval() {
    let directory = TestDirectory::new("b08-output-throughput");
    let workspace = open_workspace(directory.path(), "workspace-b08-output-throughput");
    let script = "import os\nfor _ in range(256):\n os.write(1,b'A'*8192)\n os.write(2,b'B'*8192)";
    let started = Instant::now();
    let output = workspace
        .execute_process(
            &ProcessIntent {
                capture_limit_bytes: 64,
                ..intent(&["/usr/bin/python3", "-c", script])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
    assert!(started.elapsed() < Duration::from_millis(1500));
    for (stream, end, byte) in [
        (output.stdout(), output.stdout_capture_end(), b'A'),
        (output.stderr(), output.stderr_capture_end(), b'B'),
    ] {
        assert_eq!(end, ProcessCaptureEnd::Eof);
        assert_eq!(stream.bytes(), vec![byte; 64]);
        assert_eq!(stream.omitted_bytes(), 256 * 8192 - 64);
    }
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-process-execution-{label}-{}-{}",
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

fn open_workspace(root: &Path, id: &str) -> ManagedWorkspace {
    ManagedWorkspace::open(root, WorkspaceId::new(id.to_owned()).unwrap()).unwrap()
}

#[test]
fn process_toolchains_keep_declared_roots_and_construct_fixed_environment() {
    let directory = TestDirectory::new("toolchains-config");
    let rust = directory.path().join("rust");
    let node = directory.path().join("node");
    let cargo_registry = directory.path().join("registry");
    fs::create_dir(&rust).unwrap();
    fs::create_dir(&node).unwrap();
    fs::create_dir(&cargo_registry).unwrap();
    let rust_link = directory.path().join("rust-link");
    symlink(&rust, &rust_link).unwrap();

    let toolchains =
        ProcessToolchains::open(Some(&rust_link), Some(&node), Some(&cargo_registry)).unwrap();

    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let mut workspace = open_workspace(&workspace_root, "workspace-process-toolchains");
    workspace.set_process_toolchains(toolchains).unwrap();
    assert_eq!(
        workspace.process_environment(),
        BTreeMap::from([
            (
                "PATH".to_owned(),
                "/toolchains/rust/bin:/toolchains/node/bin:/usr/local/bin:/usr/bin:/bin".to_owned(),
            ),
            (
                "LD_LIBRARY_PATH".to_owned(),
                "/toolchains/rust/lib".to_owned()
            ),
            ("HOME".to_owned(), "/tmp/codepursuit-home".to_owned()),
            (
                "CARGO_HOME".to_owned(),
                "/tmp/codepursuit-cargo-home".to_owned()
            ),
            ("CARGO_NET_OFFLINE".to_owned(), "true".to_owned()),
        ])
    );
    assert_eq!(
        workspace.process_toolchain_resources(ProcessSandboxLevel::Strong),
        vec![
            format!(
                "toolchain:rust:{}:read-only:/toolchains/rust",
                rust_link.display()
            ),
            format!(
                "toolchain:node:{}:read-only:/toolchains/node",
                node.display()
            ),
            format!(
                "toolchain:cargo-registry:{}:read-only:/tmp/codepursuit-cargo-home/registry",
                cargo_registry.display()
            ),
        ]
    );
}

#[test]
fn copy_process_toolchains_preserves_anchored_directories_and_rejects_overlap() {
    let directory = TestDirectory::new("copy-toolchains");
    let source_root = directory.path().join("source");
    let destination_root = directory.path().join("destination");
    let rust = directory.path().join("rust");
    let node = directory.path().join("node");
    let renamed_node = directory.path().join("renamed-node");
    let cargo_registry = directory.path().join("registry");
    for path in [
        &source_root,
        &destination_root,
        &rust,
        &node,
        &cargo_registry,
    ] {
        fs::create_dir(path).unwrap();
    }

    let mut source = open_workspace(&source_root, "workspace-copy-toolchains-source");
    source
        .set_process_toolchains(
            ProcessToolchains::open(Some(&rust), Some(&node), Some(&cargo_registry)).unwrap(),
        )
        .unwrap();
    let environment = source.process_environment();
    let strong_resources = source.process_toolchain_resources(ProcessSandboxLevel::Strong);
    let guarded_resources = source.process_toolchain_resources(ProcessSandboxLevel::Guarded);

    fs::rename(&node, &renamed_node).unwrap();
    fs::create_dir(&node).unwrap();
    let mut destination =
        open_workspace(&destination_root, "workspace-copy-toolchains-destination");
    destination.copy_process_toolchains_from(&source).unwrap();
    drop(source);

    assert_eq!(destination.process_environment(), environment);
    assert_eq!(
        destination.process_toolchain_resources(ProcessSandboxLevel::Strong),
        strong_resources
    );
    assert_eq!(
        destination.process_toolchain_resources(ProcessSandboxLevel::Guarded),
        guarded_resources
    );

    let mut original = open_workspace(&renamed_node, "workspace-original-node");
    original
        .set_process_toolchains(ProcessToolchains::open(Some(&rust), None, None).unwrap())
        .unwrap();
    let previous_environment = original.process_environment();
    let previous_resources = original.process_toolchain_resources(ProcessSandboxLevel::Strong);
    assert!(matches!(
        original.copy_process_toolchains_from(&destination),
        Err(ProcessExecutionError::ToolchainWorkspaceOverlap { name: "node", .. })
    ));
    assert_eq!(original.process_environment(), previous_environment);
    assert_eq!(
        original.process_toolchain_resources(ProcessSandboxLevel::Strong),
        previous_resources
    );

    let mut replacement = open_workspace(&node, "workspace-replacement-node");
    replacement
        .copy_process_toolchains_from(&destination)
        .unwrap();
    assert_eq!(replacement.process_environment(), environment);
    assert_eq!(
        replacement.process_toolchain_resources(ProcessSandboxLevel::Strong),
        strong_resources
    );
}

#[test]
fn copy_process_toolchains_clears_existing_selection_from_unselected_source() {
    let directory = TestDirectory::new("clear-copy-toolchains");
    let source_root = directory.path().join("source");
    let destination_root = directory.path().join("destination");
    let node = directory.path().join("node");
    for path in [&source_root, &destination_root, &node] {
        fs::create_dir(path).unwrap();
    }
    let source = open_workspace(&source_root, "workspace-clear-toolchains-source");
    let mut destination =
        open_workspace(&destination_root, "workspace-clear-toolchains-destination");
    destination
        .set_process_toolchains(ProcessToolchains::open(None, Some(&node), None).unwrap())
        .unwrap();
    assert_ne!(
        destination.process_environment(),
        source.process_environment()
    );
    assert!(
        !destination
            .process_toolchain_resources(ProcessSandboxLevel::Strong)
            .is_empty()
    );

    destination.copy_process_toolchains_from(&source).unwrap();
    assert_eq!(
        destination.process_environment(),
        source.process_environment()
    );
    assert!(
        destination
            .process_toolchain_resources(ProcessSandboxLevel::Strong)
            .is_empty()
    );
    assert!(
        destination
            .process_toolchain_resources(ProcessSandboxLevel::Guarded)
            .is_empty()
    );
}

#[test]
fn process_toolchains_report_missing_and_relative_configuration() {
    let directory = TestDirectory::new("toolchains-errors");
    let missing = directory.path().join("missing-rust");
    assert!(matches!(
        ProcessToolchains::open(Some(&missing), None, None),
        Err(ProcessExecutionError::Io {
            operation: "Rust toolchain root",
            ..
        })
    ));
    assert!(matches!(
        ProcessToolchains::open(Some(Path::new("relative-rust")), None, None),
        Err(ProcessExecutionError::ToolchainPathNotAbsolute { name: "rust", .. })
    ));
}

#[test]
fn guarded_process_uses_the_selected_workspace_for_cwd_and_rejects_missing_selection() {
    let directory = TestDirectory::new("selected-cwd");
    let primary_root = directory.path().join("primary");
    let linked_root = directory.path().join("linked");
    let linked_subdir = linked_root.join("nested");
    fs::create_dir(&primary_root).unwrap();
    fs::create_dir_all(&linked_subdir).unwrap();
    let primary = open_workspace(&primary_root, "workspace-selected-cwd-primary");
    let linked = open_workspace(&linked_root, "billing");
    let roots = [&primary, &linked];
    let cwd = WorkspaceId::new("billing".to_owned()).unwrap();
    let sources = ProcessExecutionSources::new(&roots, &[], &cwd);
    let output = primary
        .execute_process_with_sources(
            &ProcessIntent {
                cwd: Some(WorkspaceRelativePathV1::new("nested".to_owned()).unwrap()),
                ..intent(&["/bin/pwd"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            &sources,
            |_| {},
        )
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(output.stdout().bytes()).trim(),
        linked_subdir.display().to_string()
    );

    let primary_only = [&primary];
    let missing_cwd = ProcessExecutionSources::new(&primary_only, &[], &cwd);
    assert!(matches!(
        primary.execute_process_with_sources(
            &intent(&["/bin/true"]),
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            &missing_cwd,
            |_| {},
        ),
        Err(ProcessExecutionError::InvalidWorkspaceSelection { .. })
    ));
}

#[test]
fn process_toolchains_reject_workspace_overlap_after_resolving_symlink() {
    let directory = TestDirectory::new("toolchains-overlap");
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    let rust = workspace_root.join("rust");
    fs::create_dir(&rust).unwrap();
    let rust_link = directory.path().join("rust-link");
    symlink(&rust, &rust_link).unwrap();

    let toolchains = ProcessToolchains::open(Some(&rust_link), None, None).unwrap();
    let mut workspace = open_workspace(&workspace_root, "workspace-process-toolchains-overlap");
    assert!(matches!(
        workspace.set_process_toolchains(toolchains),
        Err(ProcessExecutionError::ToolchainWorkspaceOverlap { name: "rust", .. })
    ));
}

fn intent(argv: &[&str]) -> ProcessIntent {
    ProcessIntent {
        intent_digest: IntentDigest::new("sha256:process-test-intent".to_owned()).unwrap(),
        argv: argv.iter().map(|value| (*value).to_owned()).collect(),
        cwd: None,
        environment: BTreeMap::new(),
        stdin: ProcessStdin::Null,
        capture_limit_bytes: 1024,
        timeout: Duration::from_secs(2),
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
    }
}

fn strong_terminal_intent(argv: &[&str]) -> ProcessIntent {
    ProcessIntent {
        requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
        timeout: Duration::from_secs(5),
        ..intent(argv)
    }
}

#[test]
fn strong_background_terminal_round_trips_prompt_through_controlling_tty() {
    let directory = TestDirectory::new("strong-terminal-roundtrip");
    let workspace = open_workspace(directory.path(), "workspace-strong-terminal-roundtrip");
    let cancellation = ProcessCancellation::default();
    let process = workspace
        .start_background_terminal_process(
            &strong_terminal_intent(&[
                "/bin/sh",
                "-c",
                "test -t 0 && test -t 1 && test -t 2 || exit 11; test -r /dev/tty && test -w /dev/tty || exit 12; printf 'READY>' > /dev/tty; IFS= read -r answer < /dev/tty || exit 13; printf 'GOT:%s\\n' \"$answer\"",
            ]),
            ProcessSandboxLevel::Strong,
            &cancellation,
        )
        .unwrap();

    assert!(process.snapshot().terminal);
    process
        .write_stdin(b"hello terminal\n", Duration::from_secs(1), &cancellation)
        .unwrap();
    let output = process.join().unwrap();
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
    assert!(
        output
            .stdout()
            .bytes()
            .windows(6)
            .any(|part| part == b"READY>")
    );
    assert!(
        output
            .stdout()
            .bytes()
            .windows(b"GOT:hello terminal".len())
            .any(|part| part == b"GOT:hello terminal")
    );
    assert!(output.stderr().bytes().is_empty());
}

#[test]
fn strong_background_terminal_resize_preserves_io_and_exit() {
    let directory = TestDirectory::new("strong-terminal-resize");
    let workspace = open_workspace(directory.path(), "workspace-strong-terminal-resize");
    let cancellation = ProcessCancellation::default();
    let process = workspace
        .start_background_terminal_process(
            &strong_terminal_intent(&[
                "/bin/sh",
                "-c",
                "printf 'INITIAL:'; /usr/bin/stty size < /dev/tty || exit 11; printf 'READY1>'; IFS= read -r probe < /dev/tty || exit 12; printf 'BEFORE:'; /usr/bin/stty size < /dev/tty || exit 13; printf 'READY2>'; IFS= read -r answer < /dev/tty || exit 14; printf 'RESIZED:'; /usr/bin/stty size < /dev/tty || exit 15; printf 'GOT:%s\\n' \"$answer\"",
            ]),
            ProcessSandboxLevel::Strong,
            &cancellation,
        )
        .unwrap();
    let wait_for = |marker: &[u8]| {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = process.snapshot();
            if snapshot
                .stdout
                .bytes()
                .windows(marker.len())
                .any(|part| part == marker)
            {
                break;
            }
            assert!(!snapshot.complete, "terminal exited before {marker:?}");
            assert!(
                Instant::now() < deadline,
                "terminal did not emit {marker:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    };

    wait_for(b"READY1>");
    let initial = process.snapshot();
    assert!(
        initial
            .stdout
            .bytes()
            .windows(b"INITIAL:24 80".len())
            .any(|part| part == b"INITIAL:24 80")
    );
    for (rows, cols) in [(0, 80), (24, 0)] {
        assert!(matches!(
            process.resize_terminal(rows, cols, &cancellation),
            Err(ProcessExecutionError::InvalidTerminalSize {
                rows: rejected_rows,
                cols: rejected_cols,
            }) if rejected_rows == rows && rejected_cols == cols
        ));
    }
    let cancelled = ProcessCancellation::default();
    cancelled.cancel();
    assert!(matches!(
        process.resize_terminal(50, 150, &cancelled),
        Err(ProcessExecutionError::TerminalResizeCancelled)
    ));
    process
        .write_stdin(b"probe\n", Duration::from_secs(1), &cancellation)
        .unwrap();
    wait_for(b"READY2>");
    let before = process.snapshot();
    assert!(
        before
            .stdout
            .bytes()
            .windows(b"BEFORE:24 80".len())
            .any(|part| part == b"BEFORE:24 80")
    );

    process.resize_terminal(40, 120, &cancellation).unwrap();
    process
        .write_stdin(b"hello terminal\n", Duration::from_secs(1), &cancellation)
        .unwrap();
    let output = process.join().unwrap();
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
    for marker in [b"RESIZED:40 120".as_slice(), b"GOT:hello terminal"] {
        assert!(
            output
                .stdout()
                .bytes()
                .windows(marker.len())
                .any(|part| part == marker)
        );
    }
    assert!(output.stderr().bytes().is_empty());
    assert!(matches!(
        process.resize_terminal(40, 120, &cancellation),
        Err(ProcessExecutionError::SessionClosed)
    ));
}

#[test]
fn strong_background_pipe_rejects_terminal_resize() {
    let directory = TestDirectory::new("strong-pipe-resize");
    let workspace = open_workspace(directory.path(), "workspace-strong-pipe-resize");
    let cancellation = ProcessCancellation::default();
    let process = workspace
        .start_background_process(
            &strong_terminal_intent(&["/bin/sleep", "5"]),
            ProcessSandboxLevel::Strong,
            &cancellation,
        )
        .unwrap();
    let result = process.resize_terminal(40, 120, &cancellation);
    let output = process.stop().unwrap();
    assert!(matches!(
        result,
        Err(ProcessExecutionError::BackgroundTerminalUnavailable)
    ));
    assert_eq!(output.termination(), ProcessTermination::Cancelled);
}

#[test]
fn strong_background_terminal_stop_kills_a_new_session_descendant() {
    let directory = TestDirectory::new("strong-terminal-stop-tree");
    let workspace = open_workspace(directory.path(), "workspace-strong-terminal-stop-tree");
    let process = workspace
        .start_background_terminal_process(
            &strong_terminal_intent(&[
                "/bin/sh",
                "-c",
                "/usr/bin/setsid /bin/sh -c 'printf started > /workspace/started; /bin/sleep 1; /usr/bin/printf leaked > /workspace/leaked' & wait",
            ]),
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !directory.path().join("started").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(directory.path().join("started").exists());

    let output = process.stop().unwrap();
    assert_eq!(output.termination(), ProcessTermination::Cancelled);
    assert!(matches!(
        process.resize_terminal(40, 120, &ProcessCancellation::default()),
        Err(ProcessExecutionError::SessionClosed)
    ));
    thread::sleep(Duration::from_millis(1100));
    assert!(!directory.path().join("leaked").exists());
}

#[test]
fn strong_background_terminal_reports_partial_unread_input_write() {
    let directory = TestDirectory::new("strong-terminal-partial-write");
    let workspace = open_workspace(directory.path(), "workspace-strong-terminal-partial-write");
    let cancellation = ProcessCancellation::default();
    let process = workspace
        .start_background_terminal_process(
            &strong_terminal_intent(&[
                "/bin/sh",
                "-c",
                "/usr/bin/stty raw -echo; printf 'READY\\n'; exec /bin/sleep 3",
            ]),
            ProcessSandboxLevel::Strong,
            &cancellation,
        )
        .unwrap();
    let ready_deadline = Instant::now() + Duration::from_secs(1);
    while !process
        .snapshot()
        .stdout
        .bytes()
        .windows(5)
        .any(|part| part == b"READY")
        && Instant::now() < ready_deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        process
            .snapshot()
            .stdout
            .bytes()
            .windows(5)
            .any(|part| part == b"READY"),
        "child must be in raw no-echo mode before applying PTY backpressure"
    );
    let bytes = vec![b'x'; MAX_PROCESS_STDIN_BYTES];
    let error = process
        .write_stdin(&bytes, Duration::from_millis(50), &cancellation)
        .unwrap_err();
    assert!(error.bytes_written() > 0);
    assert!(error.bytes_written() < bytes.len());
    assert_eq!(
        process.stop().unwrap().termination(),
        ProcessTermination::Cancelled
    );
}

#[test]
fn argv_stays_literal_and_only_explicit_environment_reaches_the_child() {
    let directory = TestDirectory::new("argv-env");
    let workspace = open_workspace(directory.path(), "workspace-process-argv-env");
    let literal = "$(printf shell-substitution-must-not-run)";
    let output = workspace
        .execute_process(
            &intent(&["/usr/bin/printf", "%s", literal]),
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.effective_level(), ProcessSandboxLevel::Guarded);
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
    assert_eq!(output.stdout().bytes(), literal.as_bytes());

    let mut environment = BTreeMap::new();
    environment.insert(
        "CODEPURSUIT_VISIBLE".to_owned(),
        "visible-canary".to_owned(),
    );
    let output = workspace
        .execute_process(
            &ProcessIntent {
                environment,
                ..intent(&["/usr/bin/env"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(
        output.stdout().bytes(),
        b"CODEPURSUIT_VISIBLE=visible-canary\n"
    );
    assert!(
        !output
            .stdout()
            .bytes()
            .windows(5)
            .any(|part| part == b"HOME=")
    );
}

#[test]
fn bounded_stdin_is_written_literally_and_closed() {
    let directory = TestDirectory::new("stdin");
    let workspace = open_workspace(directory.path(), "workspace-process-stdin");
    let literal = b"$(not-a-shell)\n\0binary".to_vec();
    let output = workspace
        .execute_process(
            &ProcessIntent {
                stdin: ProcessStdin::Bytes(literal.clone()),
                ..intent(&["/usr/bin/cat"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.stdout().bytes(), literal);

    let oversized = workspace.execute_process(
        &ProcessIntent {
            stdin: ProcessStdin::Bytes(vec![0; MAX_PROCESS_STDIN_BYTES + 1]),
            ..intent(&["/usr/bin/cat"])
        },
        ProcessSandboxLevel::Guarded,
        &ProcessCancellation::default(),
        |_| {},
    );
    assert!(matches!(
        oversized,
        Err(ProcessExecutionError::StdinTooLarge)
    ));
}

#[test]
fn early_stdin_close_preserves_observed_exit_and_output() {
    let directory = TestDirectory::new("stdin-early-close");
    let workspace = open_workspace(directory.path(), "workspace-process-stdin-early-close");
    let output = workspace
        .execute_process(
            &ProcessIntent {
                stdin: ProcessStdin::Bytes(vec![b'x'; MAX_PROCESS_STDIN_BYTES]),
                ..intent(&[
                    "/bin/sh",
                    "-c",
                    "exec 0<&-; printf 'child stdout\\n'; printf 'child stderr\\n' >&2; exit 7",
                ])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .expect("an early stdin close must not erase the observed process result");

    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(7) }
    );
    assert_eq!(output.stdout().bytes(), b"child stdout\n");
    assert_eq!(output.stderr().bytes(), b"child stderr\n");
}

#[test]
fn cwd_resolution_is_anchored_and_process_output_is_bounded() {
    let directory = TestDirectory::new("cwd-output");
    let outside = TestDirectory::new("cwd-outside");
    fs::create_dir(directory.path().join("nested")).unwrap();
    symlink(outside.path(), directory.path().join("escape")).unwrap();
    let workspace = open_workspace(directory.path(), "workspace-process-cwd-output");

    let output = workspace
        .execute_process(
            &ProcessIntent {
                cwd: Some(WorkspaceRelativePathV1::new("nested".to_owned()).unwrap()),
                capture_limit_bytes: 10,
                ..intent(&["/usr/bin/printf", "BEGIN0123456789END"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.stdout().bytes(), b"BEGIN89END");
    assert_eq!(output.stdout().head_bytes(), b"BEGIN");
    assert_eq!(output.stdout().tail_bytes(), b"89END");
    assert_eq!(output.stdout().omitted_bytes(), 8);
    assert!(output.stdout().was_truncated());

    let output = workspace
        .execute_process(
            &ProcessIntent {
                capture_limit_bytes: 0,
                ..intent(&["/usr/bin/printf", "discarded"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert!(output.stdout().bytes().is_empty());
    assert_eq!(output.stdout().omitted_bytes(), 9);
    assert!(output.stdout().was_truncated());

    let output = workspace
        .execute_process(
            &ProcessIntent {
                timeout: Duration::ZERO,
                ..intent(&["/bin/sleep", "1"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.termination(), ProcessTermination::TimedOut);

    let escaped = workspace.execute_process(
        &ProcessIntent {
            cwd: Some(WorkspaceRelativePathV1::new("escape".to_owned()).unwrap()),
            ..intent(&["/usr/bin/true"])
        },
        ProcessSandboxLevel::Guarded,
        &ProcessCancellation::default(),
        |_| {},
    );
    assert!(matches!(
        escaped,
        Err(ProcessExecutionError::Workspace(
            WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        ))
    ));
}

#[test]
fn captured_process_preview_shrinks_retention_without_losing_original_omissions() {
    let directory = TestDirectory::new("preview-output");
    let workspace = open_workspace(directory.path(), "workspace-process-preview-output");
    let output = workspace
        .execute_process(
            &ProcessIntent {
                capture_limit_bytes: 10,
                ..intent(&["/usr/bin/printf", "BEGIN0123456789END"])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();

    let preview = output.stdout().preview(6);
    assert_eq!(preview.bytes(), b"BEGEND");
    assert_eq!(preview.head_bytes(), b"BEG");
    assert_eq!(preview.tail_bytes(), b"END");
    assert_eq!(preview.omitted_bytes(), 12);

    let retained = output.stdout().preview(12);
    assert_eq!(retained.bytes(), b"BEGIN89END");
    assert_eq!(retained.head_bytes(), b"BEGIN");
    assert_eq!(retained.tail_bytes(), b"89END");
    assert_eq!(retained.omitted_bytes(), 8);
}

#[test]
fn output_callback_arrives_while_process_is_running() {
    let directory = TestDirectory::new("streaming-output");
    let workspace = open_workspace(directory.path(), "workspace-process-streaming-output");
    let (chunk_sender, chunk_receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        workspace.execute_process(
            &intent(&[
                "/bin/sh",
                "-c",
                "/usr/bin/printf A; /bin/sleep 0.2; /usr/bin/printf B",
            ]),
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            move |chunk| {
                if chunk.stream == ProcessOutputStream::Stdout {
                    chunk_sender.send(chunk.bytes).unwrap();
                }
            },
        )
    });

    assert_eq!(
        chunk_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
        b"A"
    );
    assert!(!worker.is_finished());
    assert_eq!(
        chunk_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
        b"B"
    );
    let output = worker.join().unwrap().unwrap();
    assert_eq!(output.stdout().bytes(), b"AB");
    assert_eq!(output.stdout().omitted_bytes(), 0);
    assert!(!output.stdout().was_truncated());
}

#[test]
fn timeout_and_cancellation_stop_descendants() {
    let exited = TestDirectory::new("exited-tree");
    let workspace = open_workspace(exited.path(), "workspace-process-exited");
    let output = workspace
        .execute_process(
            &ProcessIntent {
                requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
                ..intent(&[
                    "/bin/sh",
                    "-c",
                    "(/bin/sleep 0.25; /usr/bin/printf leaked > exited-marker) &",
                ])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(
        output.termination(),
        ProcessTermination::Exited { code: Some(0) }
    );
    thread::sleep(Duration::from_millis(300));
    assert!(!exited.path().join("exited-marker").exists());

    let timed = TestDirectory::new("timeout-tree");
    let workspace = open_workspace(timed.path(), "workspace-process-timeout");
    let output = workspace
        .execute_process(
            &ProcessIntent {
                timeout: Duration::from_millis(40),
                requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
                ..intent(&[
                    "/bin/sh",
                    "-c",
                    "(/bin/sleep 0.25; /usr/bin/printf leaked > timeout-marker) & wait",
                ])
            },
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
    assert_eq!(output.termination(), ProcessTermination::TimedOut);
    thread::sleep(Duration::from_millis(300));
    assert!(!timed.path().join("timeout-marker").exists());

    let cancelled = TestDirectory::new("cancel-tree");
    let workspace = open_workspace(cancelled.path(), "workspace-process-cancel");
    let cancellation = ProcessCancellation::default();
    let child_cancellation = cancellation.clone();
    let worker = thread::spawn(move || {
        workspace.execute_process(
            &ProcessIntent {
                timeout: Duration::from_secs(2),
                requested_filesystem: ProcessFilesystemScope::WorkspaceReadWrite,
                ..intent(&[
                    "/bin/sh",
                    "-c",
                    "/usr/bin/printf started > started; (/bin/sleep 0.25; /usr/bin/printf leaked > cancel-marker) & wait",
                ])
            },
            ProcessSandboxLevel::Guarded,
            &child_cancellation,
            |_| {},
        )
    });
    let deadline = Instant::now() + Duration::from_secs(1);
    while !cancelled.path().join("started").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(cancelled.path().join("started").exists());
    cancellation.cancel();
    let output = worker.join().unwrap().unwrap();
    assert_eq!(output.termination(), ProcessTermination::Cancelled);
    thread::sleep(Duration::from_millis(300));
    assert!(!cancelled.path().join("cancel-marker").exists());
}
#[test]
fn strong_sibling_paths_follow_only_both_selected_roots() {
    let dir = TestDirectory::new("sibling-roots");
    for name in ["app", "shared", "private", "unrelated/other", "usr"] {
        let path = dir.path().join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("value"), name).unwrap();
    }
    let app = open_workspace(&dir.path().join("app"), "primary");
    let shared = open_workspace(&dir.path().join("shared"), "lib");
    let other = open_workspace(&dir.path().join("unrelated/other"), "other");
    let reserved = open_workspace(&dir.path().join("usr"), "app");
    let run = |roots: &[&ManagedWorkspace], cwd: &str, script: &str| {
        let sources = ProcessExecutionSources::new(roots, &[], &WorkspaceId::new(cwd).unwrap());
        let result = app
            .execute_process_with_sources(
                &intent(&["/bin/sh", "-ec", script]),
                ProcessSandboxLevel::Strong,
                &ProcessCancellation::default(),
                &sources,
                |_| {},
            )
            .unwrap();
        assert_eq!(
            result.termination(),
            ProcessTermination::Exited { code: Some(0) },
            "{script}: {result:?}"
        );
    };
    run(
        &[&app, &shared],
        "primary",
        r#"test "$(cat ../shared/value)" = shared; test ! -e ../private; test ! -w ../shared/value"#,
    );
    run(
        &[&shared, &app],
        "lib",
        r#"test "$(cat ../app/value)" = app; test ! -e ../private; test "$(pwd)" = /workspaces/lib"#,
    );
    run(
        &[&app],
        "primary",
        "test ! -e ../shared; test ! -e /workspaces/lib",
    );
    run(
        &[&app, &other],
        "primary",
        "test ! -e ../other; test -f /workspaces/other/value",
    );
    run(
        &[&app, &reserved],
        "primary",
        r#"test ! -e /usr/value; test "$(cat /workspaces/app/value)" = usr"#,
    );
}

#[test]
fn git_worktree_requires_a_matching_grant_and_bidirectional_registration() {
    let dir = TestDirectory::new("worktree-registration");
    let main = dir.path().join("main");
    let checkout = dir.path().join("checkout");
    let admin = main.join(".git/worktrees/topic");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir(&checkout).unwrap();
    let marker = checkout.join(".git");
    fs::write(&marker, format!("gitdir: {}\n", admin.display())).unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    fs::write(admin.join("gitdir"), format!("{}\n", marker.display())).unwrap();
    let tree = open_workspace(&checkout, "tree");
    let owner = open_workspace(&main, "owner");
    let selected_root = [&tree];
    let registration = || ProcessExecutionSources::for_git(&selected_root, Some(&owner));
    assert!(
        ProcessExecutionSources::for_git(&selected_root, None)
            .unwrap()
            .git_registration()
            .is_none()
    );
    let selected = registration().unwrap();
    assert_eq!(
        selected.git_registration(),
        Some((owner.binding().workspace_id(), "topic"))
    );
    assert!(matches!(
        tree.execute_process_with_sources(
            &strong_terminal_intent(&["/usr/bin/git", "status"]),
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            &selected,
            |_| {}
        ),
        Err(ProcessExecutionError::InvalidWorkspaceSelection { .. })
    ));
    fs::write(admin.join("commondir"), "../../other\n").unwrap();
    assert!(registration().is_err());
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    fs::write(admin.join("gitdir"), "elsewhere/.git\n").unwrap();
    assert!(registration().is_err());
    fs::remove_file(admin.join("gitdir")).unwrap();
    symlink(&marker, admin.join("gitdir")).unwrap();
    assert!(registration().is_err());
    fs::write(&marker, "gitdir: /unselected/.git/worktrees/topic\n").unwrap();
    assert!(registration().unwrap().git_registration().is_none());
}
