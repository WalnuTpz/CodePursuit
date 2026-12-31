#![cfg(target_os = "linux")]

use rustix::io::dup;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-preview-bwrap-{}-{}",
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

#[test]
fn production_preview_helper_reexecs_from_an_inheritable_bubblewrap_fd() {
    let directory = TestDirectory::new();
    let runtime_path = directory.path().join("runtime");
    fs::create_dir(&runtime_path).unwrap();
    let runtime_directory = File::open(&runtime_path).unwrap();
    let helper_binary = File::open(env!("CARGO_BIN_EXE_codepursuit")).unwrap();
    // `dup` is the same inheritable descriptor discipline used by the production
    // Strong mount preparation before bwrap consumes --ro-bind-fd.
    let runtime_fd = dup(&runtime_directory).unwrap();
    let helper_fd = dup(&helper_binary).unwrap();
    let runtime_fd_number = runtime_fd.as_raw_fd().to_string();
    let helper_fd_number = helper_fd.as_raw_fd().to_string();
    let mut child = Command::new("/usr/bin/bwrap")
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
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--size",
            "67108864",
            "--tmpfs",
            "/tmp",
            "--dir",
            "/run",
            "--dir",
            "/run/codepursuit-preview",
            "--bind-fd",
            &runtime_fd_number,
            "/run/codepursuit-preview",
            "--ro-bind-fd",
            &helper_fd_number,
            "/run/codepursuit-preview-role",
            "--chdir",
            "/",
            "--",
            "/run/codepursuit-preview-role",
            "__internal-preview-role",
            "app",
            "4173",
            "--",
            "/bin/sleep",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let socket_path = runtime_path.join("channel.sock");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut socket = loop {
        if socket_path.exists() {
            match UnixStream::connect(&socket_path) {
                Ok(socket) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Err(error) => panic!("connect to production helper socket: {error}"),
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            let output = child.wait_with_output().unwrap();
            panic!(
                "production helper exited before binding its channel ({status}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(
            Instant::now() < deadline,
            "production helper did not bind its UDS"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    socket.write_all(&[0]).unwrap();
    let mut readiness = [0_u8; 1];
    socket.read_exact(&mut readiness).unwrap();
    assert_eq!(
        readiness,
        [0],
        "no app listener is expected in this FD-startup test"
    );
    drop(socket);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "production helper failed under bwrap: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
