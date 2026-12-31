use codepursuit_platform::ProcessPreviewCapability;
use std::collections::BTreeMap;
use std::env;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static PREVIEW_DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct PendingPreviewDirectory {
    path: PathBuf,
    keep: bool,
}

impl PendingPreviewDirectory {
    fn new(path: PathBuf) -> Self {
        Self { path, keep: false }
    }

    fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for PendingPreviewDirectory {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

#[derive(Clone)]
pub(crate) struct PreviewOwnerChannel(Arc<PreviewOwnerChannelInner>);

struct PreviewOwnerChannelInner {
    port: u16,
    runtime_path: PathBuf,
    artifact_path: PathBuf,
    artifact_directory: File,
    app_capability: ProcessPreviewCapability,
    mcp_capability: ProcessPreviewCapability,
}

impl Drop for PreviewOwnerChannelInner {
    fn drop(&mut self) {
        remove_app_socket(&self.runtime_path);
        let _ = fs::remove_dir(&self.runtime_path);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArtifactFingerprint {
    device: u64,
    inode: u64,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewArtifact {
    name: OsString,
    fingerprint: ArtifactFingerprint,
    pub(crate) host_path: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PreviewScreenshot {
    pub(crate) bytes: Vec<u8>,
    pub(crate) media_type: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewArtifactReadError {
    Changed,
    TooLarge,
    NotRegular,
    NotImage,
    Io,
}

impl PreviewArtifactReadError {
    pub(crate) fn confirms_owner_file(self) -> bool {
        matches!(self, Self::TooLarge | Self::NotImage)
    }

    pub(crate) fn notice(self) -> &'static str {
        match self {
            Self::Changed => {
                "A preview artifact changed during capture; its bytes were not attached."
            }
            Self::TooLarge => {
                "A preview artifact exceeded the 4 MiB image limit; its bytes were not attached."
            }
            Self::NotRegular => {
                "A preview artifact was no longer a regular file; its bytes were not attached."
            }
            Self::NotImage => {
                "A changed preview artifact was not a PNG, JPEG, or WebP image; its bytes were not attached."
            }
            Self::Io => "A preview artifact could not be read safely; its bytes were not attached.",
        }
    }
}

const MAX_PREVIEW_SCREENSHOT_BYTES: usize = codepursuit_protocol::MAX_TOOL_IMAGE_BYTES;

const PREVIEW_ARTIFACT_SCAN_LIMIT: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewArtifactSnapshot {
    entries: BTreeMap<OsString, ArtifactFingerprint>,
    pub(crate) complete: bool,
}

impl PreviewArtifactSnapshot {
    pub(crate) fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            complete: true,
        }
    }
}

impl Default for PreviewArtifactSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewArtifactChanges {
    pub(crate) artifacts: Vec<PreviewArtifact>,
    pub(crate) complete: bool,
}

impl PreviewOwnerChannel {
    pub(crate) fn create(port: u16, workspace_root: &Path) -> Result<Self, String> {
        let artifact_base = preview_artifact_base()?;
        Self::create_at(port, workspace_root, &artifact_base, Path::new("/tmp"))
    }

    fn create_at(
        port: u16,
        workspace_root: &Path,
        artifact_base: &Path,
        runtime_base: &Path,
    ) -> Result<Self, String> {
        if port == 0 {
            return Err("preview port must be nonzero".to_owned());
        }
        let workspace = workspace_root
            .canonicalize()
            .map_err(|error| format!("resolve active Workspace for preview artifacts: {error}"))?;
        let projected = canonicalize_existing_ancestry(artifact_base)?;
        if projected.starts_with(&workspace) {
            return Err("preview artifact root would be inside the active Workspace".to_owned());
        }
        fs::create_dir_all(artifact_base)
            .map_err(|error| format!("create private preview artifact root: {error}"))?;
        let artifact_base = artifact_base
            .canonicalize()
            .map_err(|error| format!("resolve private preview artifact root: {error}"))?;
        if artifact_base.starts_with(&workspace) {
            return Err("preview artifact root resolves inside the active Workspace".to_owned());
        }
        let (artifact_path, artifact_directory) =
            create_unique_private_directory(&artifact_base, "owner")?;
        let artifact_cleanup = PendingPreviewDirectory::new(artifact_path.clone());

        let (runtime_path, runtime_directory) =
            create_unique_private_directory(runtime_base, "channel")?;
        let runtime_cleanup = PendingPreviewDirectory::new(runtime_path.clone());
        let runtime_host_path = runtime_path.clone();
        let app_capability = ProcessPreviewCapability::background_application(
            port,
            runtime_directory
                .try_clone()
                .map_err(|error| format!("duplicate preview channel directory: {error}"))?,
            runtime_host_path.clone(),
        )
        .map_err(|error| error.to_string())?;
        let mcp_capability = ProcessPreviewCapability::stdio_mcp(
            port,
            runtime_directory
                .try_clone()
                .map_err(|error| format!("duplicate preview channel directory: {error}"))?,
            artifact_directory
                .try_clone()
                .map_err(|error| format!("duplicate preview artifact directory: {error}"))?,
            runtime_host_path,
        )
        .map_err(|error| error.to_string())?;
        let artifact_path = artifact_cleanup.keep();
        let runtime_path = runtime_cleanup.keep();
        Ok(Self(Arc::new(PreviewOwnerChannelInner {
            port,
            runtime_path,
            artifact_path,
            artifact_directory,
            app_capability,
            mcp_capability,
        })))
    }

    pub(crate) fn port(&self) -> u16 {
        self.0.port
    }

    pub(crate) fn app_capability(&self) -> ProcessPreviewCapability {
        self.0.app_capability.clone()
    }

    pub(crate) fn mcp_capability(&self) -> ProcessPreviewCapability {
        self.0.mcp_capability.clone()
    }

    pub(crate) fn cleanup_app_socket(&self) {
        remove_app_socket(&self.0.runtime_path);
    }

    #[cfg(test)]
    fn artifact_path(&self) -> &Path {
        &self.0.artifact_path
    }

    #[cfg(test)]
    fn runtime_path(&self) -> &Path {
        &self.0.runtime_path
    }

    pub(crate) fn snapshot_artifacts(&self) -> Result<PreviewArtifactSnapshot, String> {
        use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

        let entries_path = format!("/proc/self/fd/{}", self.0.artifact_directory.as_raw_fd());
        let entries = fs::read_dir(entries_path)
            .map_err(|error| format!("list owner preview artifacts: {error}"))?;
        let mut snapshot = PreviewArtifactSnapshot::new();
        for (scanned, entry) in entries.enumerate() {
            if scanned == PREVIEW_ARTIFACT_SCAN_LIMIT {
                snapshot.complete = false;
                break;
            }
            let entry =
                entry.map_err(|error| format!("read owner preview artifact entry: {error}"))?;
            let name = entry.file_name();
            if name.as_bytes().contains(&b'/') || name == "." || name == ".." {
                continue;
            }
            let name_c = CString::new(name.as_bytes())
                .map_err(|_| "owner preview artifact has an invalid file name".to_owned())?;
            let opened = match openat(
                &self.0.artifact_directory,
                name_c.as_c_str(),
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            ) {
                Ok(opened) => opened,
                Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => continue,
                Err(error) => {
                    return Err(format!(
                        "open preview artifact without following links: {error}"
                    ));
                }
            };
            let stat =
                fstat(&opened).map_err(|error| format!("stat owner preview artifact: {error}"))?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                continue;
            }
            snapshot.entries.insert(name, artifact_fingerprint(&stat));
        }
        Ok(snapshot)
    }

    pub(crate) fn changed_artifacts(
        &self,
        before: &PreviewArtifactSnapshot,
    ) -> Result<PreviewArtifactChanges, String> {
        let after = self.snapshot_artifacts()?;
        let complete = before.complete && after.complete;
        if !complete {
            return Ok(PreviewArtifactChanges {
                artifacts: Vec::new(),
                complete: false,
            });
        }
        let mut changed = Vec::new();
        for (name, fingerprint) in after.entries {
            if before.entries.get(&name) == Some(&fingerprint) {
                continue;
            }
            if changed.len() == 8 {
                return Ok(PreviewArtifactChanges {
                    artifacts: Vec::new(),
                    complete: false,
                });
            }
            changed.push(PreviewArtifact {
                host_path: self.0.artifact_path.join(&name),
                name,
                fingerprint,
            });
        }
        Ok(PreviewArtifactChanges {
            artifacts: changed,
            complete: true,
        })
    }

    pub(crate) fn read_screenshot(
        &self,
        artifact: &PreviewArtifact,
    ) -> Result<PreviewScreenshot, PreviewArtifactReadError> {
        use rustix::fs::{FileType, OFlags, fstat, openat};

        if artifact.name.as_bytes().contains(&b'/') || artifact.name == "." || artifact.name == ".."
        {
            return Err(PreviewArtifactReadError::Changed);
        }
        let name = CString::new(artifact.name.as_bytes())
            .map_err(|_| PreviewArtifactReadError::Changed)?;
        let opened = openat(
            &self.0.artifact_directory,
            name.as_c_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .map_err(|_| PreviewArtifactReadError::Io)?;
        let file = File::from(opened);
        let before = fstat(&file).map_err(|_| PreviewArtifactReadError::Io)?;
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
            return Err(PreviewArtifactReadError::NotRegular);
        }
        if artifact_fingerprint(&before) != artifact.fingerprint {
            return Err(PreviewArtifactReadError::Changed);
        }
        if artifact.fingerprint.size > MAX_PREVIEW_SCREENSHOT_BYTES as u64 {
            return Err(PreviewArtifactReadError::TooLarge);
        }

        let mut bytes = Vec::new();
        (&file)
            .take((MAX_PREVIEW_SCREENSHOT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| PreviewArtifactReadError::Io)?;
        let after = fstat(&file).map_err(|_| PreviewArtifactReadError::Io)?;
        if artifact_fingerprint(&after) != artifact.fingerprint
            || bytes.len() as u64 != artifact.fingerprint.size
        {
            return Err(PreviewArtifactReadError::Changed);
        }
        if bytes.len() > MAX_PREVIEW_SCREENSHOT_BYTES {
            return Err(PreviewArtifactReadError::TooLarge);
        }
        let media_type = crate::input::preview_image_media_type(&bytes)
            .ok_or(PreviewArtifactReadError::NotImage)?;
        Ok(PreviewScreenshot { bytes, media_type })
    }
}

fn artifact_fingerprint(stat: &rustix::fs::Stat) -> ArtifactFingerprint {
    ArtifactFingerprint {
        device: stat.st_dev,
        inode: stat.st_ino,
        size: u64::try_from(stat.st_size).unwrap_or_default(),
        modified_seconds: stat.st_mtime,
        modified_nanoseconds: i64::try_from(stat.st_mtime_nsec).unwrap_or(i64::MAX),
        changed_seconds: stat.st_ctime,
        changed_nanoseconds: i64::try_from(stat.st_ctime_nsec).unwrap_or(i64::MAX),
    }
}

fn remove_app_socket(runtime_path: &Path) {
    let _ = fs::remove_file(runtime_path.join("channel.sock"));
}

fn preview_artifact_base() -> Result<PathBuf, String> {
    let xdg = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let state_home = xdg
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .ok_or_else(|| "preview artifacts require absolute XDG_STATE_HOME or HOME".to_owned())?;
    Ok(state_home.join("codepursuit/previews"))
}

fn canonicalize_existing_ancestry(path: &Path) -> Result<PathBuf, String> {
    let mut current = path.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match current.canonicalize() {
            Ok(mut canonical) => {
                for component in suffix.iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or_else(|| format!("cannot resolve preview artifact ancestry: {error}"))?;
                suffix.push(name.to_os_string());
                if !current.pop() {
                    return Err(format!("cannot resolve preview artifact ancestry: {error}"));
                }
            }
            Err(error) => return Err(format!("resolve preview artifact ancestry: {error}")),
        }
    }
}

fn create_unique_private_directory(parent: &Path, label: &str) -> Result<(PathBuf, File), String> {
    use rustix::fs::{Mode, OFlags, open};

    for _ in 0..32 {
        let sequence = PREVIEW_DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock predates the Unix epoch".to_owned())?
            .as_nanos();
        let path = parent.join(format!(
            "{label}-{}-{nanos:x}-{sequence:x}",
            std::process::id()
        ));
        match rustix::fs::mkdir(&path, Mode::from_raw_mode(0o700)) {
            Ok(()) => {
                let opened = open(
                    &path,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|error| format!("open private preview directory: {error}"))?;
                return Ok((path, opened.into()));
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(format!("create private preview directory: {error}")),
        }
    }
    Err("could not allocate a unique private preview directory".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let path = env::temp_dir().join(format!(
                "codepursuit-preview-owner-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn bind_app_socket(runtime_path: &Path) -> std::os::unix::net::UnixListener {
        use std::os::unix::fs::FileTypeExt;

        // The app binds under its short guest mount. Keep the fixture in TMPDIR
        // but address its directory by fd so bind does not depend on TMPDIR length.
        let directory = File::open(runtime_path).unwrap();
        let address = format!("/proc/self/fd/{}/channel.sock", directory.as_raw_fd());
        let listener = std::os::unix::net::UnixListener::bind(address).unwrap();
        let metadata = fs::symlink_metadata(runtime_path.join("channel.sock")).unwrap();
        assert!(metadata.file_type().is_socket());
        listener
    }

    #[test]
    fn artifacts_are_confined_regular_files_and_survive_channel_cleanup() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let artifact_base = root.0.join("state");
        let runtime_base = root.0.join("runtime");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&artifact_base).unwrap();
        fs::create_dir(&runtime_base).unwrap();
        let channel =
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base)
                .unwrap();
        let artifact_path = channel.artifact_path().to_path_buf();
        let runtime_path = channel.runtime_path().to_path_buf();
        let screenshot = artifact_path.join("screen.png");
        let outside = root.0.join("secret.txt");
        let png = b"\x89PNG\r\n\x1a\n pixels";
        fs::write(&screenshot, png).unwrap();
        fs::write(&outside, b"not an artifact").unwrap();
        std::os::unix::fs::symlink(&outside, artifact_path.join("outside-link")).unwrap();
        let _socket = bind_app_socket(&runtime_path);

        let before = PreviewArtifactSnapshot::new();
        let changed = channel.changed_artifacts(&before).unwrap();
        assert!(changed.complete);
        assert_eq!(changed.artifacts.len(), 1);
        assert_eq!(changed.artifacts[0].host_path, screenshot);
        let captured = channel.read_screenshot(&changed.artifacts[0]).unwrap();
        assert_eq!(captured.bytes, png);
        assert_eq!(captured.media_type, "image/png");
        let mut misleading_host_path = changed.artifacts[0].clone();
        misleading_host_path.host_path = outside;
        assert_eq!(
            channel
                .read_screenshot(&misleading_host_path)
                .unwrap()
                .bytes,
            png,
            "capture is anchored to the owner directory fd and scanned name"
        );

        drop(channel);
        assert!(!runtime_path.exists());
        assert!(artifact_path.exists());
        assert!(screenshot.is_file());
    }

    #[test]
    fn stopped_preview_socket_is_removed_without_deleting_retained_artifacts() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let artifact_base = root.0.join("state");
        let runtime_base = root.0.join("runtime");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&artifact_base).unwrap();
        fs::create_dir(&runtime_base).unwrap();
        let channel =
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base)
                .unwrap();
        let runtime_path = channel.runtime_path().to_path_buf();
        let artifact_path = channel.artifact_path().to_path_buf();
        let socket_path = runtime_path.join("channel.sock");
        let screenshot = artifact_path.join("screen.png");
        fs::write(&screenshot, b"png fixture").unwrap();
        let _socket = bind_app_socket(&runtime_path);

        channel.cleanup_app_socket();

        assert!(!socket_path.exists());
        assert!(artifact_path.exists());
        assert!(screenshot.is_file());
    }

    #[test]
    fn artifact_directory_is_rejected_before_creation_when_inside_workspace() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let artifact_base = workspace.join("state");
        let runtime_base = root.0.join("runtime");
        fs::create_dir(&runtime_base).unwrap();
        assert!(
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base,)
                .is_err()
        );
        assert!(!artifact_base.exists());
    }

    #[test]
    fn failed_channel_setup_removes_only_its_new_empty_directories() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let artifact_base = root.0.join("state");
        let runtime_base = root.0.join("missing-runtime");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&artifact_base).unwrap();

        assert!(
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base,)
                .is_err()
        );

        assert_eq!(fs::read_dir(&artifact_base).unwrap().count(), 0);
        assert!(!runtime_base.exists());
    }

    #[test]
    fn oversized_artifact_directory_is_bounded_and_reported_incomplete() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let artifact_base = root.0.join("state");
        let runtime_base = root.0.join("runtime");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&artifact_base).unwrap();
        fs::create_dir(&runtime_base).unwrap();
        let channel =
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base)
                .unwrap();
        for index in 0..300 {
            fs::write(
                channel.artifact_path().join(format!("artifact-{index:03}")),
                b"x",
            )
            .unwrap();
        }

        let snapshot = channel.snapshot_artifacts().unwrap();
        let changed = channel
            .changed_artifacts(&PreviewArtifactSnapshot::new())
            .unwrap();

        assert!(!snapshot.complete);
        assert_eq!(snapshot.entries.len(), PREVIEW_ARTIFACT_SCAN_LIMIT);
        assert!(!changed.complete);
        assert!(changed.artifacts.is_empty());
    }

    #[test]
    fn scanned_preview_artifact_must_keep_its_identity_through_capture() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let artifact_base = root.0.join("state");
        let runtime_base = root.0.join("runtime");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&artifact_base).unwrap();
        fs::create_dir(&runtime_base).unwrap();
        let channel =
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base)
                .unwrap();
        let screenshot = channel.artifact_path().join("screen.png");
        fs::write(&screenshot, b"\x89PNG\r\n\x1a\n before").unwrap();
        let scanned = channel
            .changed_artifacts(&PreviewArtifactSnapshot::new())
            .unwrap();
        fs::write(&screenshot, b"\x89PNG\r\n\x1a\n changed after scan").unwrap();

        assert_eq!(
            channel.read_screenshot(&scanned.artifacts[0]),
            Err(PreviewArtifactReadError::Changed)
        );
    }

    #[test]
    fn preview_screenshot_capture_rejects_oversized_and_non_image_files() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let artifact_base = root.0.join("state");
        let runtime_base = root.0.join("runtime");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&artifact_base).unwrap();
        fs::create_dir(&runtime_base).unwrap();
        let channel =
            PreviewOwnerChannel::create_at(4173, &workspace, &artifact_base, &runtime_base)
                .unwrap();
        let artifact_path = channel.artifact_path();
        let oversized = artifact_path.join("oversized.png");
        File::create(&oversized)
            .unwrap()
            .set_len((MAX_PREVIEW_SCREENSHOT_BYTES + 1) as u64)
            .unwrap();
        let non_image = artifact_path.join("document.bin");
        fs::write(&non_image, b"not a screenshot").unwrap();
        let scanned = channel
            .changed_artifacts(&PreviewArtifactSnapshot::new())
            .unwrap();
        let oversized_artifact = scanned
            .artifacts
            .iter()
            .find(|artifact| artifact.host_path == oversized)
            .unwrap();
        let non_image_artifact = scanned
            .artifacts
            .iter()
            .find(|artifact| artifact.host_path == non_image)
            .unwrap();

        assert_eq!(
            channel.read_screenshot(oversized_artifact),
            Err(PreviewArtifactReadError::TooLarge)
        );
        assert_eq!(
            channel.read_screenshot(non_image_artifact),
            Err(PreviewArtifactReadError::NotImage)
        );
    }
}
