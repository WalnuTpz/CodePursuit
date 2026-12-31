//! A one-time inventory of the checkout, outside the directory the child can write.
//! The file is local to this root. No Session or backup needs it to reopen.
use super::*;
use codepursuit_core::IntentDigest;
use codepursuit_platform::{
    ProcessCancellation, ProcessCaptureEnd, ProcessFilesystemScope, ProcessIntent,
    ProcessNetworkPolicy, ProcessSandboxLevel, ProcessStdin, ProcessTermination,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

pub(super) type Entries = BTreeMap<PathBuf, [u8; 32]>;

fn name(spec: &BackgroundCodingRootSpec) -> String {
    format!(
        ".{}.{}.initial",
        spec.child_session_id, spec.root_identity.inode
    )
}

fn checksum(spec: &BackgroundCodingRootSpec, bytes: &[u8]) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    // Earlier inventories could include files added during Git preparation.
    hash.update(b"codepursuit-initial-checkout-v3\0");
    hash.update(serde_json::to_vec(spec)?);
    hash.update(bytes);
    Ok(hash.finalize().into())
}

// A detached HEAD alone doesn't say which files came from checkout. Compare
// against the admitted commit and list untracked paths without ignore rules.
// Git writes HEAD after populating the tree. Also keep later writes which Git
// can overlook, such as a new file inside .git or a change of permissions.
const CHECKOUT_CHANGES: &str = r#"
set -e
git_read() {
    /usr/bin/git --no-optional-locks --no-replace-objects -c core.hooksPath=/dev/null -c core.fsmonitor=false "$@"
}
git_read diff-index --no-ext-diff --no-textconv --no-renames --name-only -z "$1" --
git_read ls-files --others --directory -z --
# prepare_git_workspace uses an empty template, imports objects, then writes
# local config before checkout. Only the object store predates that config.
/usr/bin/find .git -xdev -path .git/objects -prune -o ! -type d ! -samefile .git/config ! -newercc .git/config -print0 -quit
/usr/bin/find . -xdev ! -type d -newercc .git/HEAD -print0 -quit
"#;

fn verify_checkout(staging: &File, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
    // Mount the same open directory inspected by inventory, even across a rename.
    let workspace = ManagedWorkspace::open(
        format!("/proc/self/fd/{}/.", staging.as_raw_fd()),
        WorkspaceId::new(spec.workspace_id.clone()).map_err(invalid)?,
    )
    .map_err(invalid)?;
    let intent = ProcessIntent {
        intent_digest: IntentDigest::new("coding-checkout-read-only").expect("non-empty intent"),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            CHECKOUT_CHANGES.into(),
            "coding-checkout".into(),
            spec.base_commit.clone(),
        ],
        cwd: None,
        environment: BTreeMap::from([
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
            ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ]),
        stdin: ProcessStdin::Null,
        capture_limit_bytes: 64 * 1024,
        timeout: Duration::from_secs(30),
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
    };
    let output = workspace
        .execute_process(
            &intent,
            ProcessSandboxLevel::Strong,
            &ProcessCancellation::default(),
            |_| {},
        )
        .map_err(invalid)?;
    if output.termination() != (ProcessTermination::Exited { code: Some(0) }) {
        return Err(invalid(format!(
            "Could not verify the prepared checkout ({:?}): {}",
            output.termination(),
            crate::tools::render_captured_stream(output.stderr()).trim_end(),
        )));
    }
    if output.stdout_capture_end() != ProcessCaptureEnd::Eof
        || output.stderr_capture_end() != ProcessCaptureEnd::Eof
    {
        return Err(invalid(
            "The Git checkout inspection ended with incomplete output",
        ));
    }
    let changes = output.stdout().bytes();
    if !changes.is_empty() {
        let path = changes.split(|b| *b == 0).next().unwrap();
        return Err(invalid(format!(
            "The prepared checkout changed before publication. Review {:?} before releasing it.",
            OsStr::from_bytes(path)
        )));
    }
    Ok(())
}

pub(super) fn record(
    container: &File,
    staging: &File,
    spec: &BackgroundCodingRootSpec,
) -> io::Result<()> {
    // Only a prepared, detached checkout of the admitted commit supplies a baseline.
    let git = match open_child(staging, ".git") {
        Ok(git) => git,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut head = String::new();
    File::from(openat(&git, "HEAD", flags, Mode::empty())?).read_to_string(&mut head)?;
    if head.trim_end() != spec.base_commit {
        return Err(invalid(
            "the prepared checkout no longer matches its base commit",
        ));
    }
    let mut bytes = Vec::new();
    for (path, entry) in super::release::inventory(staging, spec)?.entries {
        bytes.extend_from_slice(&entry.digest);
        bytes.extend_from_slice(path.as_os_str().as_bytes());
        bytes.push(0);
    }
    // Never rescan for the baseline after verification. A later edit must
    // differ from these saved bytes when release checks the workspace.
    verify_checkout(staging, spec)?;
    // Exclusive creation prevents a second publication from blessing later edits.
    // Write the checksum first so even a truncated file ending on a record boundary
    // cannot be mistaken for the original checkout.
    let mut file = File::from(openat(
        container,
        name(spec),
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o400),
    )?);
    file.write_all(&checksum(spec, &bytes)?)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    container.sync_all()
}

pub(super) fn load(
    container: &File,
    spec: &BackgroundCodingRootSpec,
) -> io::Result<Option<Entries>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut file = match openat(container, name(spec), flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o222 != 0
        || u64::from(meta.uid()) != spec.root_identity.uid
    {
        return Err(invalid(
            "the initial workspace inventory is not a read-only owner file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let Some((saved, mut data)) = bytes.split_at_checked(32) else {
        return Ok(None);
    };
    if saved != checksum(spec, data)? {
        return Ok(None);
    }
    let mut entries = Entries::new();
    while !data.is_empty() {
        let Some((digest, rest)) = data.split_first_chunk::<32>() else {
            return Ok(None);
        };
        let Some(end) = rest.iter().position(|byte| *byte == 0) else {
            return Ok(None);
        };
        entries.insert(PathBuf::from(OsStr::from_bytes(&rest[..end])), *digest);
        data = &rest[end + 1..];
    }
    Ok(Some(entries))
}

pub(super) fn remove(container: &File, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
    match unlinkat(container, name(spec), AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[path = "baseline_tests.rs"]
pub(crate) mod tests;
