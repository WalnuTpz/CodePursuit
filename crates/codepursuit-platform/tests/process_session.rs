use codepursuit_core::IntentDigest;
use codepursuit_platform::{
    MAX_PROCESS_STDIN_BYTES, ManagedWorkspace, ProcessCancellation, ProcessExecutionError,
    ProcessFilesystemScope, ProcessIntent, ProcessNetworkPolicy, ProcessSandboxLevel,
    ProcessSession, ProcessStdin, ProcessTermination,
};
use codepursuit_protocol::WorkspaceId;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-process-session-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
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
        intent_digest: IntentDigest::new("sha256:process-session-test".to_owned()).unwrap(),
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

fn start(workspace: &ManagedWorkspace, intent: &ProcessIntent) -> ProcessSession {
    workspace
        .start_process_session(
            intent,
            ProcessSandboxLevel::Guarded,
            &ProcessCancellation::default(),
        )
        .unwrap()
}

#[test]
fn session_keeps_one_child_for_multiple_round_trips_and_notifications() {
    let directory = TestDirectory::new("round-trips");
    let workspace = workspace(directory.path(), "workspace-process-session-round-trips");
    let mut session = start(
        &workspace,
        &intent(&[
            "/bin/sh",
            "-c",
            "while IFS= read -r line; do case \"$line\" in note) printf 'notification\\n' ;; *) printf 'response:%s\\n' \"$line\" ;; esac; done",
        ]),
    );

    session
        .write(
            b"note\n",
            Duration::from_secs(1),
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"notification\n"
    );
    session
        .write(
            b"one\n",
            Duration::from_secs(1),
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"response:one\n"
    );
    session
        .write(
            b"two\n",
            Duration::from_secs(1),
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"response:two\n"
    );
    session.close().unwrap();
}

#[test]
fn session_read_cancellation_is_bounded_and_leaves_close_to_owner() {
    let directory = TestDirectory::new("cancel-read");
    let workspace = workspace(directory.path(), "workspace-process-session-cancel-read");
    let mut session = start(
        &workspace,
        &intent(&["/bin/sh", "-c", "IFS= read -r line; sleep 10"]),
    );
    session
        .write(
            b"request\n",
            Duration::from_secs(1),
            &ProcessCancellation::default(),
        )
        .unwrap();
    let cancellation = ProcessCancellation::default();
    let child_cancellation = cancellation.clone();
    let worker = thread::spawn(move || {
        let result = session.read_line(1024, Duration::from_secs(10), &child_cancellation);
        (session, result)
    });
    thread::sleep(Duration::from_millis(40));
    cancellation.cancel();
    let (mut session, result) = worker.join().unwrap();
    assert!(matches!(
        result,
        Err(ProcessExecutionError::SessionTerminated(
            ProcessTermination::Cancelled
        ))
    ));
    session.close().unwrap();
}

#[test]
fn blocked_stdin_times_out_and_close_reaps_the_process_tree() {
    let directory = TestDirectory::new("blocked-stdin");
    let workspace = workspace(directory.path(), "workspace-process-session-blocked-stdin");
    let mut session = start(
        &workspace,
        &intent(&[
            "/bin/sh",
            "-c",
            "/bin/sleep 10 & printf '%s %s\\n' \"$$\" \"$!\"; wait",
        ]),
    );
    let cancellation = ProcessCancellation::default();
    let pids = session
        .read_line(1024, Duration::from_secs(1), &cancellation)
        .unwrap();
    let pids = String::from_utf8(pids).unwrap();
    let started = Instant::now();
    assert!(matches!(
        session.write(
            &vec![b'x'; MAX_PROCESS_STDIN_BYTES],
            Duration::from_millis(80),
            &cancellation,
        ),
        Err(ProcessExecutionError::SessionTerminated(
            ProcessTermination::TimedOut
        ))
    ));
    session.close().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let mut pids = pids.split_whitespace();
    assert!(!PathBuf::from(format!("/proc/{}", pids.next().unwrap())).exists());
    let child_stat = PathBuf::from(format!("/proc/{}/stat", pids.next().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match fs::read_to_string(&child_stat) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Ok(stat) if stat.contains(") Z ") => break,
            state => {
                assert!(
                    Instant::now() < deadline,
                    "descendant survived close: {state:?}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[test]
fn closed_stdout_is_not_reported_as_an_exited_process() {
    let directory = TestDirectory::new("stdout-eof");
    let workspace = workspace(directory.path(), "workspace-process-session-stdout-eof");
    let mut session = start(
        &workspace,
        &intent(&["/bin/sh", "-c", "exec 1>&-; exec /bin/sleep 10"]),
    );
    assert!(matches!(
        session.read_line(
            1024,
            Duration::from_secs(1),
            &ProcessCancellation::default()
        ),
        Err(ProcessExecutionError::SessionEof)
    ));
    session.close().unwrap();
}

#[test]
fn session_close_does_not_wait_for_detached_stderr_owners() {
    let directory = TestDirectory::new("detached-stderr");
    let workspace = workspace(
        directory.path(),
        "workspace-process-session-detached-stderr",
    );
    let mut session = start(
        &workspace,
        &intent(&[
            "python3",
            "-c",
            "import subprocess,sys; subprocess.Popen(['/bin/sleep','1.5'], start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL); print('ready',flush=True); sys.stdin.readline()",
        ]),
    );
    assert_eq!(
        session
            .read_line(32, Duration::from_secs(1), &ProcessCancellation::default())
            .unwrap(),
        b"ready\n"
    );
    let started = Instant::now();
    session.close().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "close waited for an unrelated stderr holder"
    );
}

#[test]
fn session_rejects_unterminated_frame_overflow() {
    let directory = TestDirectory::new("frame-overflow");
    let workspace = workspace(directory.path(), "workspace-process-session-frame-overflow");
    let mut session = start(
        &workspace,
        &intent(&["/bin/sh", "-c", "printf '0123456789\\n'"]),
    );
    assert!(matches!(
        session.read_line(5, Duration::from_secs(1), &ProcessCancellation::default()),
        Err(ProcessExecutionError::SessionFrameTooLarge { maximum_bytes: 5 })
    ));
    session.close().unwrap();
}

#[test]
fn session_reads_exact_lsp_body_and_preserves_prefetched_frame() {
    let directory = TestDirectory::new("exact-lsp-body");
    let workspace = workspace(directory.path(), "workspace-process-session-exact-lsp-body");
    let mut session = start(
        &workspace,
        &intent(&[
            "/bin/sh",
            "-c",
            "printf 'Content-Length: 4\\r\\n\\r\\n'; printf '\\303\\251\\nz'; printf 'Content-Length: 4\\r\\n\\r\\nnext'",
        ]),
    );

    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"Content-Length: 4\r\n"
    );
    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"\r\n"
    );
    assert_eq!(
        session
            .read_exact(4, Duration::from_secs(1), &ProcessCancellation::default())
            .unwrap(),
        b"\xc3\xa9\nz"
    );
    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"Content-Length: 4\r\n"
    );
    assert_eq!(
        session
            .read_line(
                1024,
                Duration::from_secs(1),
                &ProcessCancellation::default()
            )
            .unwrap(),
        b"\r\n"
    );
    assert_eq!(
        session
            .read_exact(4, Duration::from_secs(1), &ProcessCancellation::default())
            .unwrap(),
        b"next"
    );
    session.close().unwrap();
}

#[test]
fn session_read_exact_partial_body_times_out() {
    let directory = TestDirectory::new("exact-timeout");
    let workspace = workspace(directory.path(), "workspace-process-session-exact-timeout");
    let mut session = start(
        &workspace,
        &intent(&["/bin/sh", "-c", "printf 'abc'; sleep 10"]),
    );
    assert!(matches!(
        session.read_exact(
            5,
            Duration::from_millis(100),
            &ProcessCancellation::default()
        ),
        Err(ProcessExecutionError::SessionTerminated(
            ProcessTermination::TimedOut
        ))
    ));
    session.close().unwrap();
}

#[test]
fn session_read_exact_reports_eof_before_body_is_complete() {
    let directory = TestDirectory::new("exact-eof");
    let workspace = workspace(directory.path(), "workspace-process-session-exact-eof");
    let mut session = start(
        &workspace,
        &intent(&[
            "/bin/sh",
            "-c",
            "printf 'abc'; exec 1>&-; exec /bin/sleep 10",
        ]),
    );
    assert!(matches!(
        session.read_exact(5, Duration::from_secs(1), &ProcessCancellation::default()),
        Err(ProcessExecutionError::SessionEof)
    ));
    session.close().unwrap();
}

#[test]
fn strong_session_proves_setup_and_keeps_workspace_confinement() {
    let directory = TestDirectory::new("strong-round-trip");
    let outside = TestDirectory::new("strong-outside");
    fs::write(directory.path().join("visible"), b"workspace-visible").unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, b"host-secret").unwrap();
    let workspace = workspace(directory.path(), "workspace-process-session-strong");
    let intent = ProcessIntent {
        argv: vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "while IFS= read -r line; do test -r /workspace/visible && test ! -e \"$1\" && printf 'ok\\n'; done".to_owned(),
            "codepursuit-session-strong".to_owned(),
            secret.to_str().unwrap().to_owned(),
        ],
        ..intent(&["/bin/true"])
    };
    let cancellation = ProcessCancellation::default();
    let mut session = match workspace.start_process_session(
        &intent,
        ProcessSandboxLevel::Strong,
        &cancellation,
    ) {
        Ok(session) => session,
        Err(ProcessExecutionError::StrongSandboxUnavailable)
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            return;
        }
        Err(error) => panic!("Strong session failed: {error}"),
    };
    session
        .write(b"request\n", Duration::from_secs(1), &cancellation)
        .unwrap();
    assert_eq!(
        session
            .read_line(1024, Duration::from_secs(1), &cancellation)
            .unwrap(),
        b"ok\n"
    );
    session.close().unwrap();
}

const TMPFS_SESSION_PROBE: &str = r#"
import os
import subprocess
import sys

marker = sys.argv[1]
with open('/tmp/session-probe', 'w') as scratch:
    scratch.write(marker)
child = subprocess.Popen([
    '/usr/bin/python3', '-u', '-c', '''
import os
import time
with open('/tmp/session-probe') as scratch:
    marker = scratch.read()
    stat = os.statvfs('/tmp')
    print(marker, stat.f_frsize * stat.f_blocks, flush=True)
    while True:
        time.sleep(1)
''', marker + '-child'
], stdout=subprocess.PIPE, text=True, start_new_session=True)
child_result = child.stdout.readline().strip()
stat = os.statvfs('/tmp')
print('ready', child_result, stat.f_frsize * stat.f_blocks, flush=True)
for request in sys.stdin:
    if request.strip() == 'read':
        with open('/tmp/session-probe') as scratch:
            print('value', scratch.read(), flush=True)
"#;

fn tmpfs_probe_intent(marker: &str) -> ProcessIntent {
    ProcessIntent {
        timeout: Duration::from_secs(5),
        ..intent(&["/usr/bin/python3", "-u", "-c", TMPFS_SESSION_PROBE, marker])
    }
}

fn tmpfs_probe_marker(label: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "codepursuit-tmpfs-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn extended_strong_session_or_skip(
    workspace: &ManagedWorkspace,
    intent: &ProcessIntent,
) -> Option<(ProcessSession, u32)> {
    let before = process_children("/proc/thread-self/children");
    match workspace.start_process_session_with_extended_tmpfs(
        intent,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
    ) {
        Ok(session) => {
            let started: Vec<_> = process_children("/proc/thread-self/children")
                .into_iter()
                .filter(|pid| !before.contains(pid))
                .collect();
            assert_eq!(started.len(), 1, "expected one new bubblewrap process");
            Some((session, started[0]))
        }
        Err(ProcessExecutionError::StrongSandboxUnavailable)
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit bubblewrap Strong enforcement");
            None
        }
        Err(error) => panic!("Strong session failed: {error}"),
    }
}

fn process_children(path: impl AsRef<Path>) -> Vec<u32> {
    fs::read_to_string(path)
        .unwrap()
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

fn read_session_line(session: &mut ProcessSession) -> String {
    String::from_utf8(
        session
            .read_line(
                1024,
                Duration::from_secs(5),
                &ProcessCancellation::default(),
            )
            .unwrap(),
    )
    .unwrap()
}

fn assert_extended_probe_ready(session: &mut ProcessSession, marker: &str) {
    assert_eq!(
        read_session_line(session),
        format!("ready {marker} 536870912 536870912\n")
    );
}

// Guest PIDs differ from those in the test's /proc. Follow only this session's descendants
// and match argv markers while they are live, then inspect those processes after close.
fn probe_processes(root_pid: u32, markers: &[&str]) -> Vec<PathBuf> {
    let mut found = vec![None; markers.len()];
    let mut pending = vec![root_pid];
    while let Some(pid) = pending.pop() {
        let path = PathBuf::from(format!("/proc/{pid}"));
        let Ok(command_line) = fs::read(path.join("cmdline")) else {
            continue;
        };
        let mut arguments = command_line.split(|byte| *byte == 0);
        if arguments.next() == Some(b"/usr/bin/python3".as_slice()) {
            for argument in arguments {
                for (index, marker) in markers.iter().enumerate() {
                    if argument == marker.as_bytes() {
                        assert!(found[index].is_none(), "duplicate probe marker: {marker}");
                        found[index] = Some(path.clone());
                    }
                }
            }
        }
        pending.extend(process_children(path.join(format!("task/{pid}/children"))));
    }
    found
        .into_iter()
        .zip(markers)
        .map(|(path, marker)| path.unwrap_or_else(|| panic!("probe process not found: {marker}")))
        .collect()
}

fn assert_probe_processes_stopped(processes: &[PathBuf]) {
    let deadline = Instant::now() + Duration::from_secs(2);
    for process in processes {
        let stat_path = process.join("stat");
        loop {
            match fs::read_to_string(&stat_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Ok(stat) if stat.contains(") Z ") => break,
                state => {
                    assert!(
                        Instant::now() < deadline,
                        "scratch consumer survived close: {process:?}: {state:?}"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

#[test]
fn strong_extended_tmpfs_is_shared_with_children_but_isolated_per_session() {
    let directory = TestDirectory::new("extended-tmpfs");
    let workspace = workspace(directory.path(), "workspace-extended-tmpfs");
    let first_marker = tmpfs_probe_marker("first");
    let second_marker = tmpfs_probe_marker("second");
    let Some((mut first, first_pid)) =
        extended_strong_session_or_skip(&workspace, &tmpfs_probe_intent(&first_marker))
    else {
        return;
    };
    assert_extended_probe_ready(&mut first, &first_marker);
    let (mut second, second_pid) =
        extended_strong_session_or_skip(&workspace, &tmpfs_probe_intent(&second_marker))
            .expect("a second Strong session starts after the first");
    assert_extended_probe_ready(&mut second, &second_marker);

    let first_child = format!("{first_marker}-child");
    let second_child = format!("{second_marker}-child");
    let first_processes = probe_processes(first_pid, &[&first_marker, &first_child]);
    let second_processes = probe_processes(second_pid, &[&second_marker, &second_child]);
    first
        .write(
            b"read\n",
            Duration::from_secs(5),
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(
        read_session_line(&mut first),
        format!("value {first_marker}\n")
    );

    let default_probe = ProcessIntent {
        timeout: Duration::from_secs(5),
        ..intent(&[
            "/usr/bin/python3",
            "-u",
            "-c",
            "import os,sys; s=os.statvfs('/tmp'); print(s.f_frsize*s.f_blocks,flush=True); sys.stdin.read()",
        ])
    };
    let mut standard = workspace
        .start_process_session(
            &default_probe,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(read_session_line(&mut standard), "67108864\n");
    standard.close().unwrap();

    first.close().unwrap();
    assert_probe_processes_stopped(&first_processes);
    second
        .write(
            b"read\n",
            Duration::from_secs(5),
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(
        read_session_line(&mut second),
        format!("value {second_marker}\n")
    );
    second.close().unwrap();
    assert_probe_processes_stopped(&second_processes);
}

#[test]
fn strong_extended_tmpfs_is_released_after_cancel_and_timeout() {
    let directory = TestDirectory::new("extended-tmpfs-interruption");
    let workspace = workspace(directory.path(), "workspace-extended-tmpfs-interruption");
    for cancel in [true, false] {
        let marker = tmpfs_probe_marker(if cancel { "cancel" } else { "timeout" });
        let Some((mut session, root_pid)) =
            extended_strong_session_or_skip(&workspace, &tmpfs_probe_intent(&marker))
        else {
            return;
        };
        assert_extended_probe_ready(&mut session, &marker);
        let child = format!("{marker}-child");
        let processes = probe_processes(root_pid, &[&marker, &child]);
        let cancellation = ProcessCancellation::default();

        if cancel {
            let reader_cancellation = cancellation.clone();
            let (started, waiting) = std::sync::mpsc::channel();
            let worker = thread::spawn(move || {
                started.send(()).unwrap();
                let result = session.read_line(1024, Duration::from_secs(5), &reader_cancellation);
                (session, result)
            });
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            cancellation.cancel();
            let (mut session, result) = worker.join().unwrap();
            assert!(matches!(
                result,
                Err(ProcessExecutionError::SessionTerminated(
                    ProcessTermination::Cancelled
                ))
            ));
            session.close().unwrap();
        } else {
            assert!(matches!(
                session.read_line(1024, Duration::from_millis(100), &cancellation),
                Err(ProcessExecutionError::SessionTerminated(
                    ProcessTermination::TimedOut
                ))
            ));
            session.close().unwrap();
        }
        assert_probe_processes_stopped(&processes);
    }
}
