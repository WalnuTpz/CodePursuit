//! A worktree's absolute gitdir is a claim to check against an already granted root.
//! Only descriptor-relative paths under the two roots are opened on the host.
use super::*;
use crate::{SAFE_RESOLVE, map_resolution_error, syscall, validate_directory, validate_regular};
use rustix::fs::{FileType, fstat, openat2};

#[derive(Debug)]
pub(super) struct GitWorktree {
    pub(super) owner: WorkspaceId,
    pub(super) common: File,
    pub(super) name: String,
}

fn open_metadata(root: &File, path: &Path, directory: bool) -> Result<File, WorkspaceFsError> {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    let file = openat2(root, path, flags, Mode::empty(), SAFE_RESOLVE)
        .map_err(|e| map_resolution_error("open Git worktree registration", e))?;
    Ok(file.into())
}

fn read_marker(file: &File) -> Result<String, WorkspaceFsError> {
    let stat = fstat(file).map_err(|e| syscall("stat Git worktree registration", e))?;
    validate_regular(&stat)?;
    let mut bytes = Vec::new();
    file.take(4097)
        .read_to_end(&mut bytes)
        .map_err(|e| WorkspaceFsError::Io {
            operation: "read Git worktree registration",
            errno: e.raw_os_error().unwrap_or(-1),
        })?;
    if bytes.len() > 4096 {
        return Err(WorkspaceFsError::FileTooLarge);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|_| WorkspaceFsError::UnsafeFileType)
}

impl GitWorktree {
    pub(super) fn discover(
        tree: &ManagedWorkspace,
        owner: &ManagedWorkspace,
    ) -> Result<Option<Self>, ProcessExecutionError> {
        let marker = match open_metadata(&tree.root, Path::new(".git"), false) {
            Ok(file) => file,
            Err(WorkspaceFsError::Io { errno, .. }) if errno == Errno::NOENT.raw_os_error() => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let stat = fstat(&marker).map_err(|e| syscall("stat Git marker", e))?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            return Ok(None);
        }
        let marker = read_marker(&marker)?;
        let Some(target) = marker.strip_prefix("gitdir: ") else {
            return Ok(None);
        };
        let common_path = proc_fd_path(&owner.root, "resolve Git main Workspace")?.join(".git");
        let Ok(remainder) = Path::new(target).strip_prefix(common_path.join("worktrees")) else {
            return Ok(None);
        };
        let Some(name) = remainder.file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        if remainder.as_os_str() != name || name.contains(['\0', '\n', '\r']) {
            return Ok(None);
        }
        tree.revalidate_root()?;
        owner.revalidate_root()?;
        let common = open_metadata(&owner.root, Path::new(".git"), true)?;
        validate_directory(&fstat(&common).map_err(|e| syscall("stat Git common directory", e))?)?;
        let registration = open_metadata(&common, &Path::new("worktrees").join(name), true)?;
        let back = read_marker(&open_metadata(&registration, Path::new("gitdir"), false)?)?;
        let relative = read_marker(&open_metadata(
            &registration,
            Path::new("commondir"),
            false,
        )?)?;
        if Path::new(&back) != proc_fd_path(&tree.root, "resolve Git working tree")?.join(".git")
            || relative != "../.."
        {
            return Err(ProcessExecutionError::InvalidWorkspaceSelection {
                detail: "Git worktree registration does not match the selected Workspace"
                    .to_owned(),
            });
        }
        Ok(Some(Self {
            owner: owner.binding().workspace_id().clone(),
            common,
            name: name.to_owned(),
        }))
    }
}
