use super::{
    ManagedWorkspace, SAFE_RESOLVE, WorkspaceFsError, identity_fields, map_not_directory_entry,
    map_not_directory_resolution, map_resolution_error, mount_id, platform_identity, syscall,
    validate_directory, validate_policy_path, validate_regular,
};
use codepursuit_core::{
    PlatformFileIdentityV1, Sha256Digest, WorkspaceRelativePathV1, WorkspaceRootBindingV1,
};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustix::fs::{Dir, FileType, Mode, OFlags, fstat, openat2};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::num::NonZeroUsize;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const LINE_WINDOW_READ_BUFFER_BYTES: usize = 8 * 1024;
const MAX_DISCOVERY_IGNORE_BYTES: usize = 256 * 1024;

type DiscoveryVisitor<'a> =
    dyn FnMut(&Path, Option<&mut File>) -> Result<bool, WorkspaceFsError> + 'a;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedWorkspaceBytes {
    bytes: Vec<u8>,
    truncated: bool,
}

impl BoundedWorkspaceBytes {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn was_truncated(&self) -> bool {
        self.truncated
    }
}

/// A bounded window of LF-delimited file lines.
///
/// Each returned line excludes its trailing LF byte (0x0A). Every other byte,
/// including a preceding CR byte (0x0D), is preserved. Its `read_version` binds the Workspace
/// root, path, stable file identity, and SHA-256 digest of the complete file (up to the managed
/// 64 MiB cap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLineWindow {
    lines: Vec<Vec<u8>>,
    first_line: usize,
    next_line: Option<usize>,
    final_line_truncated: bool,
    truncated_at_byte: Option<u64>,
    byte_offset: u64,
    returned_bytes: u64,
    size_bytes: u64,
    read_version: String,
}

/// A bounded byte window whose version binds the complete file snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceByteWindow {
    bytes: Vec<u8>,
    size_bytes: u64,
    read_version: String,
}

impl WorkspaceByteWindow {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    pub fn read_version(&self) -> &str {
        &self.read_version
    }
}

/// Metadata observed for one confined regular Workspace file whose bytes were hashed for its
/// `read_version`, but not decoded or returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileMetadata {
    size_bytes: u64,
    permissions: u32,
    read_version: String,
}

impl WorkspaceFileMetadata {
    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    /// The file's ordinary permission bits (`0o000..=0o777`).
    pub fn permissions(&self) -> u32 {
        self.permissions
    }

    pub fn read_version(&self) -> &str {
        &self.read_version
    }
}

impl WorkspaceLineWindow {
    pub fn lines(&self) -> &[Vec<u8>] {
        &self.lines
    }

    pub fn first_line(&self) -> usize {
        self.first_line
    }

    pub fn next_line(&self) -> Option<usize> {
        self.next_line
    }

    pub fn final_line_was_truncated(&self) -> bool {
        self.final_line_truncated
    }

    /// Offset of the first omitted source byte. A caller decoding UTF-8 must also
    /// account for any incomplete character at the end of the retained bytes.
    pub fn truncated_at_byte(&self) -> Option<u64> {
        self.truncated_at_byte
    }

    /// Start of the represented source range, or the file size if the line is past EOF.
    pub fn byte_offset(&self) -> u64 {
        self.byte_offset
    }

    /// Number of source bytes represented by the lines, including LF for complete lines.
    /// This includes an incomplete UTF-8 tail if one was retained in a truncated line.
    pub fn returned_bytes(&self) -> u64 {
        self.returned_bytes
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    pub fn read_version(&self) -> &str {
        &self.read_version
    }

    /// Build the opaque read token from the full snapshot observed on one confined descriptor.
    pub fn read_version_for_snapshot(
        binding: &WorkspaceRootBindingV1,
        target: &WorkspaceRelativePathV1,
        identity: &PlatformFileIdentityV1,
        content_digest: &Sha256Digest,
    ) -> String {
        let workspace_id = binding.workspace_id().as_str().as_bytes();
        let root_identity = binding.root_identity().as_bytes();
        let path = target.as_str().as_bytes();
        let identity = identity.as_bytes();
        let mut hasher = Sha256::new();
        hasher.update(b"skein-workspace-read-version-v3\0");
        hasher.update(
            u64::try_from(workspace_id.len())
                .expect("WorkspaceId length fits the framed u64 length")
                .to_be_bytes(),
        );
        hasher.update(workspace_id);
        hasher.update(
            u64::try_from(root_identity.len())
                .expect("PlatformFileIdentityV1 length fits the framed u64 length")
                .to_be_bytes(),
        );
        hasher.update(root_identity);
        hasher.update(
            u64::try_from(path.len())
                .expect("WorkspaceRelativePathV1 length fits the framed u64 length")
                .to_be_bytes(),
        );
        hasher.update(path);
        hasher.update(
            u64::try_from(identity.len())
                .expect("PlatformFileIdentityV1 length fits the framed u64 length")
                .to_be_bytes(),
        );
        hasher.update(identity);
        hasher.update(content_digest.as_bytes());
        let digest = Sha256Digest::from_bytes(hasher.finalize().into());
        format!("sha256:{}", digest.to_lower_hex())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDirectoryEntry {
    name: OsString,
    kind: WorkspaceEntryKind,
}

impl WorkspaceDirectoryEntry {
    pub fn name(&self) -> &OsStr {
        &self.name
    }

    pub fn kind(&self) -> WorkspaceEntryKind {
        self.kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDirectoryListing {
    entries: Vec<WorkspaceDirectoryEntry>,
    truncated: bool,
    listing_version: String,
}

impl WorkspaceDirectoryListing {
    pub fn entries(&self) -> &[WorkspaceDirectoryEntry] {
        &self.entries
    }

    pub fn was_truncated(&self) -> bool {
        self.truncated
    }

    pub fn listing_version(&self) -> &str {
        &self.listing_version
    }
}

impl ManagedWorkspace {
    /// Observe stable metadata and a content-bound version for one confined regular file.
    /// The content is streamed through SHA-256 but is not decoded or returned.
    pub fn read_file_metadata(
        &self,
        target: &WorkspaceRelativePathV1,
    ) -> Result<WorkspaceFileMetadata, WorkspaceFsError> {
        self.revalidate_root()?;
        validate_policy_path(target)?;
        let owned = openat2(
            &self.root,
            target.as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
            SAFE_RESOLVE,
        )
        .map_err(|error| map_resolution_error("open Workspace file for metadata", error))?;
        self.metadata_from_file(target, &File::from(owned), None)
            .map(|metadata| metadata.expect("metadata without cancellation completes"))
    }

    /// Bind a search location to the descriptor passed to the discovery visitor.
    /// Positional reads leave the scanner's buffered position intact.
    pub fn discovery_read_version(
        &self,
        target: &WorkspaceRelativePathV1,
        file: &File,
        cancellation: &super::ProcessCancellation,
    ) -> Result<Option<String>, WorkspaceFsError> {
        validate_policy_path(target)?;
        match self.metadata_from_file(target, file, Some(cancellation)) {
            Ok(metadata) => Ok(metadata.map(|observed| observed.read_version)),
            Err(WorkspaceFsError::FileTooLarge) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn metadata_from_file(
        &self,
        target: &WorkspaceRelativePathV1,
        file: &File,
        cancellation: Option<&super::ProcessCancellation>,
    ) -> Result<Option<WorkspaceFileMetadata>, WorkspaceFsError> {
        let before = fstat(file).map_err(|error| syscall("stat Workspace metadata", error))?;
        validate_regular(&before)?;
        if u64::try_from(before.st_size).unwrap_or(u64::MAX)
            > codepursuit_core::MAX_MANAGED_BLOB_BYTES
        {
            return Err(WorkspaceFsError::FileTooLarge);
        }
        let mut hasher = Sha256::new();
        let mut total_bytes = 0u64;
        let mut buffer = [0u8; LINE_WINDOW_READ_BUFFER_BYTES];
        loop {
            if cancellation.is_some_and(super::ProcessCancellation::is_cancelled) {
                return Ok(None);
            }
            let read =
                file.read_at(&mut buffer, total_bytes)
                    .map_err(|error| WorkspaceFsError::Io {
                        operation: "hash Workspace file metadata",
                        errno: error.raw_os_error().unwrap_or(-1),
                    })?;
            if read == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(read as u64);
            if total_bytes > codepursuit_core::MAX_MANAGED_BLOB_BYTES {
                return Err(WorkspaceFsError::FileTooLarge);
            }
            hasher.update(&buffer[..read]);
        }
        let after = fstat(file).map_err(|error| syscall("restat Workspace metadata", error))?;
        if identity_fields(&before) != identity_fields(&after) {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let size_bytes =
            u64::try_from(after.st_size).map_err(|_| WorkspaceFsError::UnsafeFileType)?;
        if total_bytes != size_bytes {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let identity = platform_identity(file, &after)?;
        let content_digest = Sha256Digest::from_bytes(hasher.finalize().into());
        let read_version = WorkspaceLineWindow::read_version_for_snapshot(
            &self.binding,
            target,
            &identity,
            &content_digest,
        );

        Ok(Some(WorkspaceFileMetadata {
            size_bytes,
            permissions: after.st_mode & 0o777,
            read_version,
        }))
    }

    pub fn read_bounded(
        &self,
        target: &WorkspaceRelativePathV1,
        max_bytes: usize,
    ) -> Result<BoundedWorkspaceBytes, WorkspaceFsError> {
        self.read_optional_bounded(target, max_bytes)?
            .ok_or_else(|| syscall("open Workspace file for bounded read", Errno::NOENT))
    }

    pub fn read_optional_bounded(
        &self,
        target: &WorkspaceRelativePathV1,
        max_bytes: usize,
    ) -> Result<Option<BoundedWorkspaceBytes>, WorkspaceFsError> {
        self.revalidate_root()?;
        validate_policy_path(target)?;
        let owned = match openat2(
            &self.root,
            target.as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
            SAFE_RESOLVE,
        ) {
            Ok(owned) => owned,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => {
                return Err(map_resolution_error(
                    "open Workspace file for bounded read",
                    error,
                ));
            }
        };
        let mut file: File = owned.into();
        let before = fstat(&file).map_err(|error| syscall("stat Workspace bounded read", error))?;
        validate_regular(&before)?;

        let mut bytes = Vec::new();
        file.by_ref()
            .take(
                u64::try_from(max_bytes)
                    .unwrap_or(u64::MAX)
                    .saturating_add(1),
            )
            .read_to_end(&mut bytes)
            .map_err(|error| WorkspaceFsError::Io {
                operation: "read Workspace file with bound",
                errno: error.raw_os_error().unwrap_or(-1),
            })?;
        let after =
            fstat(&file).map_err(|error| syscall("restat Workspace bounded read", error))?;
        if identity_fields(&before) != identity_fields(&after) {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let truncated = bytes.len() > max_bytes;
        bytes.truncate(max_bytes);
        Ok(Some(BoundedWorkspaceBytes { bytes, truncated }))
    }

    /// Read one byte window from a confined regular file while hashing its complete snapshot.
    pub fn read_byte_window(
        &self,
        target: &WorkspaceRelativePathV1,
        offset: u64,
        max_bytes: NonZeroUsize,
    ) -> Result<WorkspaceByteWindow, WorkspaceFsError> {
        if u64::try_from(max_bytes.get()).unwrap_or(u64::MAX)
            > codepursuit_core::MAX_MANAGED_BLOB_BYTES
        {
            return Err(WorkspaceFsError::FileTooLarge);
        }
        self.revalidate_root()?;
        validate_policy_path(target)?;
        let owned = openat2(
            &self.root,
            target.as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
            SAFE_RESOLVE,
        )
        .map_err(|error| map_resolution_error("open Workspace file for byte read", error))?;
        let mut file: File = owned.into();
        let before = fstat(&file).map_err(|error| syscall("stat Workspace byte read", error))?;
        validate_regular(&before)?;
        if u64::try_from(before.st_size).unwrap_or(u64::MAX)
            > codepursuit_core::MAX_MANAGED_BLOB_BYTES
        {
            return Err(WorkspaceFsError::FileTooLarge);
        }

        let window_end = offset.saturating_add(u64::try_from(max_bytes.get()).unwrap_or(u64::MAX));
        let mut bytes = Vec::with_capacity(max_bytes.get());
        let mut hasher = Sha256::new();
        let mut total_bytes = 0u64;
        let mut buffer = [0u8; LINE_WINDOW_READ_BUFFER_BYTES];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| WorkspaceFsError::Io {
                    operation: "read Workspace file byte window",
                    errno: error.raw_os_error().unwrap_or(-1),
                })?;
            if read == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(read as u64);
            if total_bytes > codepursuit_core::MAX_MANAGED_BLOB_BYTES {
                return Err(WorkspaceFsError::FileTooLarge);
            }
            hasher.update(&buffer[..read]);

            let chunk_start = total_bytes - read as u64;
            let chunk_end = total_bytes;
            if offset < chunk_end && window_end > chunk_start {
                let selected_start = usize::try_from(offset.saturating_sub(chunk_start))
                    .expect("selected byte offset is bounded by one read buffer");
                let selected_end = usize::try_from(window_end.min(chunk_end) - chunk_start)
                    .expect("selected byte window is bounded by one read buffer");
                bytes.extend_from_slice(&buffer[selected_start..selected_end]);
            }
        }

        let after = fstat(&file).map_err(|error| syscall("restat Workspace byte read", error))?;
        if identity_fields(&before) != identity_fields(&after) {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let size_bytes =
            u64::try_from(after.st_size).map_err(|_| WorkspaceFsError::UnsafeFileType)?;
        if total_bytes != size_bytes {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let identity = platform_identity(&file, &after)?;
        let content_digest = Sha256Digest::from_bytes(hasher.finalize().into());
        let read_version = WorkspaceLineWindow::read_version_for_snapshot(
            &self.binding,
            target,
            &identity,
            &content_digest,
        );

        Ok(WorkspaceByteWindow {
            bytes,
            size_bytes,
            read_version,
        })
    }

    pub fn read_line_window(
        &self,
        target: &WorkspaceRelativePathV1,
        line_start: NonZeroUsize,
        line_count: NonZeroUsize,
        max_bytes: usize,
    ) -> Result<WorkspaceLineWindow, WorkspaceFsError> {
        self.revalidate_root()?;
        validate_policy_path(target)?;
        let owned = openat2(
            &self.root,
            target.as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
            SAFE_RESOLVE,
        )
        .map_err(|error| map_resolution_error("open Workspace file for line read", error))?;
        let mut file: File = owned.into();
        let before = fstat(&file).map_err(|error| syscall("stat Workspace line read", error))?;
        validate_regular(&before)?;
        if u64::try_from(before.st_size).unwrap_or(u64::MAX)
            > codepursuit_core::MAX_MANAGED_BLOB_BYTES
        {
            return Err(WorkspaceFsError::FileTooLarge);
        }

        let first_line = line_start.get();
        let requested_count = line_count.get();
        let mut current_line = 1usize;
        let mut selected_line = None;
        let mut completed_lines = 0usize;
        let mut retained_bytes = 0usize;
        let mut retained_newlines = 0u64;
        let mut byte_offset = None;
        let mut current_line_truncated = false;
        let mut final_line_truncated = false;
        let mut truncated_at_byte = None;
        let mut page_complete = false;
        let mut next_line = None;
        let mut lines = Vec::new();
        let mut buffer = [0u8; LINE_WINDOW_READ_BUFFER_BYTES];
        let mut hasher = Sha256::new();
        let mut total_bytes = 0u64;

        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| WorkspaceFsError::Io {
                    operation: "read Workspace file line window",
                    errno: error.raw_os_error().unwrap_or(-1),
                })?;
            if read == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(read as u64);
            if total_bytes > codepursuit_core::MAX_MANAGED_BLOB_BYTES {
                return Err(WorkspaceFsError::FileTooLarge);
            }
            hasher.update(&buffer[..read]);

            for (index, &byte) in buffer[..read].iter().enumerate() {
                if page_complete {
                    next_line = Some(current_line);
                    break;
                }

                if current_line < first_line {
                    if byte == b'\n' {
                        current_line += 1;
                    }
                    continue;
                }

                byte_offset.get_or_insert(total_bytes - read as u64 + index as u64);
                if selected_line.is_none() && byte != b'\n' && retained_bytes == max_bytes {
                    next_line = Some(current_line);
                    page_complete = true;
                    break;
                }

                let line_index = match selected_line {
                    Some(index) => index,
                    None => {
                        lines.push(Vec::new());
                        let index = lines.len() - 1;
                        selected_line = Some(index);
                        index
                    }
                };

                if byte == b'\n' {
                    if !current_line_truncated {
                        retained_newlines += 1;
                    }
                    completed_lines += 1;
                    selected_line = None;
                    current_line += 1;
                    if current_line_truncated {
                        final_line_truncated = true;
                        page_complete = true;
                    } else if completed_lines == requested_count {
                        page_complete = true;
                    }
                    current_line_truncated = false;
                } else if retained_bytes < max_bytes {
                    lines[line_index].push(byte);
                    retained_bytes += 1;
                } else {
                    current_line_truncated = true;
                    truncated_at_byte.get_or_insert(total_bytes - read as u64 + index as u64);
                }
            }
        }

        if selected_line.is_some() && current_line_truncated {
            final_line_truncated = true;
        }

        let after = fstat(&file).map_err(|error| syscall("restat Workspace line read", error))?;
        if identity_fields(&before) != identity_fields(&after) {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let size_bytes =
            u64::try_from(after.st_size).map_err(|_| WorkspaceFsError::UnsafeFileType)?;
        if total_bytes != size_bytes {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        let identity = platform_identity(&file, &after)?;
        let content_digest = Sha256Digest::from_bytes(hasher.finalize().into());
        let read_version = WorkspaceLineWindow::read_version_for_snapshot(
            &self.binding,
            target,
            &identity,
            &content_digest,
        );

        Ok(WorkspaceLineWindow {
            lines,
            first_line,
            next_line,
            final_line_truncated,
            truncated_at_byte,
            byte_offset: byte_offset.unwrap_or(size_bytes),
            returned_bytes: retained_bytes as u64 + retained_newlines,
            size_bytes,
            read_version,
        })
    }

    pub fn list_bounded(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
        max_entries: usize,
    ) -> Result<WorkspaceDirectoryListing, WorkspaceFsError> {
        self.list_page(directory, max_entries, None)
    }

    /// List the smallest direct-entry names after `after`, ordered by their raw bytes.
    /// The version binds the Workspace, directory identity, and observed names and types.
    pub fn list_page(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
        max_entries: usize,
        after: Option<&OsStr>,
    ) -> Result<WorkspaceDirectoryListing, WorkspaceFsError> {
        let handle = self.open_directory_handle(directory)?;
        let before = fstat(&handle).map_err(|error| syscall("stat Workspace directory", error))?;
        let mut selected = BTreeMap::new();
        let mut truncated = false;
        let mut entries_hasher = Sha256::new();
        entries_hasher.update(b"skein-workspace-list-entries-v1\0");
        let mut directory_entries = Dir::read_from(&handle)
            .map_err(|error| syscall("open Workspace directory stream", error))?;
        for entry in &mut directory_entries {
            let entry = entry.map_err(|error| syscall("list Workspace directory", error))?;
            let raw_name = entry.file_name().to_bytes();
            if matches!(raw_name, b"." | b"..") {
                continue;
            }
            let file_type = entry.file_type();
            hash_listing_field(&mut entries_hasher, raw_name);
            hash_listing_field(&mut entries_hasher, &file_type.as_raw_mode().to_be_bytes());
            if after.is_some_and(|after| raw_name <= after.as_bytes()) {
                continue;
            }
            let name = OsString::from_vec(raw_name.to_vec());
            let kind = entry_kind(file_type);
            if selected.len() < max_entries {
                selected.insert(name, kind);
            } else {
                truncated = true;
                if selected
                    .last_key_value()
                    .is_some_and(|(last, _)| name < *last)
                {
                    selected.pop_last();
                    selected.insert(name, kind);
                }
            }
        }
        let after_stat =
            fstat(&handle).map_err(|error| syscall("restat Workspace directory", error))?;
        if identity_fields(&before) != identity_fields(&after_stat) {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }

        let identity = platform_identity(&handle, &after_stat)?;
        let entry_digest = Sha256Digest::from_bytes(entries_hasher.finalize().into());
        let mut hasher = Sha256::new();
        hasher.update(b"skein-workspace-list-version-v1\0");
        for field in [
            self.binding.workspace_id().as_str().as_bytes(),
            self.binding.root_identity().as_bytes(),
            directory
                .map_or(".", WorkspaceRelativePathV1::as_str)
                .as_bytes(),
            identity.as_bytes(),
            entry_digest.as_bytes(),
        ] {
            hash_listing_field(&mut hasher, field);
        }
        let digest = Sha256Digest::from_bytes(hasher.finalize().into());
        Ok(WorkspaceDirectoryListing {
            entries: selected
                .into_iter()
                .map(|(name, kind)| WorkspaceDirectoryEntry { name, kind })
                .collect(),
            truncated,
            listing_version: format!("list-sha256:{}", digest.to_lower_hex()),
        })
    }

    /// Visit regular files visible from an optional Workspace-relative directory or file.
    ///
    /// This is deliberately a small discovery primitive for read-only tools. It does not consult
    /// a Git index or any Git metadata outside the Workspace. Traversal is anchored to validated
    /// directory handles, applies in-Workspace `.gitignore` files for directory discovery,
    /// includes hidden files, and never follows symlinks. An explicitly named regular file is
    /// visited directly and bypasses discovery ignores. The return value is `true` when the
    /// complete tree was visited and `false` when the visitor requested a normal stop.
    pub fn visit_discovery_files(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
        should_open: &mut dyn FnMut(&Path) -> bool,
        visitor: &mut DiscoveryVisitor<'_>,
    ) -> Result<bool, WorkspaceFsError> {
        self.revalidate_root()?;
        if let Some(directory) = directory {
            validate_policy_path(directory)?;
        }
        let complete = match directory {
            Some(target) => self.visit_discovery_target(target, should_open, visitor)?,
            None => self.visit_discovery_directory_scope(None, should_open, visitor)?,
        };
        self.revalidate_root()?;
        Ok(complete)
    }

    /// Visit regular files visible from an optional Workspace-relative directory.
    ///
    /// This keeps `workspace.glob` directory-scoped while `workspace.search` can address one
    /// explicitly named regular file through `visit_discovery_files`.
    pub fn visit_discovery_directories(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
        should_open: &mut dyn FnMut(&Path) -> bool,
        visitor: &mut DiscoveryVisitor<'_>,
    ) -> Result<bool, WorkspaceFsError> {
        self.revalidate_root()?;
        if let Some(directory) = directory {
            validate_policy_path(directory)?;
        }
        let complete = self.visit_discovery_directory_scope(directory, should_open, visitor)?;
        self.revalidate_root()?;
        Ok(complete)
    }

    fn visit_discovery_directory_scope(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
        should_open: &mut dyn FnMut(&Path) -> bool,
        visitor: &mut DiscoveryVisitor<'_>,
    ) -> Result<bool, WorkspaceFsError> {
        let (handle, mut ignores, relative_directory) = self.open_discovery_directory(directory)?;
        self.visit_discovery_directory(
            &handle,
            &relative_directory,
            &mut ignores,
            should_open,
            visitor,
        )
    }

    fn visit_discovery_target(
        &self,
        target: &WorkspaceRelativePathV1,
        should_open: &mut dyn FnMut(&Path) -> bool,
        visitor: &mut DiscoveryVisitor<'_>,
    ) -> Result<bool, WorkspaceFsError> {
        let resolved = self.resolve_parent(target)?;
        let path = PathBuf::from(target.as_str());
        match open_discovery_directory_handle(self, &resolved.parent, &resolved.leaf) {
            Ok(_) => {
                return self.visit_discovery_directory_scope(Some(target), should_open, visitor);
            }
            Err(WorkspaceFsError::Io { errno, .. }) if errno == Errno::NOTDIR.raw_os_error() => {}
            Err(error) => return Err(error),
        }

        let mut file = open_discovery_file_handle(&resolved.parent, &resolved.leaf)?;
        let before =
            fstat(&file).map_err(|error| syscall("stat Workspace discovery file", error))?;
        validate_regular(&before)?;
        if !should_open(&path) {
            return visitor(&path, None);
        }
        let complete = visitor(&path, Some(&mut file))?;
        let after =
            fstat(&file).map_err(|error| syscall("restat Workspace discovery file", error))?;
        if identity_fields(&before) != identity_fields(&after) {
            return Err(WorkspaceFsError::ExpectedBaseConflict);
        }
        Ok(complete)
    }

    fn open_discovery_directory(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
    ) -> Result<(File, Vec<DiscoveryIgnore>, PathBuf), WorkspaceFsError> {
        let mut handle = self
            .root
            .try_clone()
            .map_err(|error| WorkspaceFsError::Io {
                operation: "duplicate anchored Workspace discovery handle",
                errno: error.raw_os_error().unwrap_or(-1),
            })?;
        let mut relative_directory = PathBuf::new();
        let mut ignores = Vec::new();
        let components = directory
            .map(|directory| directory.as_str().split('/').collect::<Vec<_>>())
            .unwrap_or_default();

        for component in components {
            if let Some(ignore) = read_discovery_ignore(&handle, &relative_directory)? {
                ignores.push(ignore);
            }
            let child = open_discovery_directory_handle(self, &handle, component)?;
            handle = child;
            relative_directory.push(component);
        }
        if let Some(ignore) = read_discovery_ignore(&handle, &relative_directory)? {
            ignores.push(ignore);
        }
        Ok((handle, ignores, relative_directory))
    }

    fn visit_discovery_directory(
        &self,
        directory: &File,
        relative_directory: &Path,
        ignores: &mut Vec<DiscoveryIgnore>,
        should_open: &mut dyn FnMut(&Path) -> bool,
        visitor: &mut DiscoveryVisitor<'_>,
    ) -> Result<bool, WorkspaceFsError> {
        let mut entries = Vec::new();
        let mut directory_entries = Dir::read_from(directory)
            .map_err(|error| syscall("open Workspace discovery directory stream", error))?;
        for entry in &mut directory_entries {
            let entry =
                entry.map_err(|error| syscall("list Workspace discovery directory", error))?;
            let raw_name = entry.file_name().to_bytes();
            if matches!(raw_name, b"." | b"..") || raw_name.eq_ignore_ascii_case(b".git") {
                continue;
            }
            entries.push(DiscoveryEntry {
                name: OsString::from_vec(raw_name.to_vec()),
                kind: entry_kind(entry.file_type()),
            });
        }
        entries.sort_by(|left, right| {
            left.name
                .as_os_str()
                .as_bytes()
                .cmp(right.name.as_os_str().as_bytes())
        });

        for entry in entries {
            let path = if relative_directory.as_os_str().is_empty() {
                PathBuf::from(&entry.name)
            } else {
                relative_directory.join(&entry.name)
            };
            if discovery_ignored(ignores, &path, entry.kind == WorkspaceEntryKind::Directory) {
                continue;
            }

            match entry.kind {
                WorkspaceEntryKind::Directory => {
                    let child = open_discovery_directory_handle(self, directory, &entry.name)?;
                    let child_ignore = read_discovery_ignore(&child, &path)?;
                    let has_child_ignore = child_ignore.is_some();
                    if let Some(ignore) = child_ignore {
                        ignores.push(ignore);
                    }
                    let complete = self.visit_discovery_directory(
                        &child,
                        &path,
                        ignores,
                        should_open,
                        visitor,
                    )?;
                    if has_child_ignore {
                        ignores.pop();
                    }
                    if !complete {
                        return Ok(false);
                    }
                }
                WorkspaceEntryKind::File => {
                    if should_open(&path) {
                        let mut file = open_discovery_file_handle(directory, &entry.name)?;
                        let before = fstat(&file)
                            .map_err(|error| syscall("stat Workspace discovery file", error))?;
                        validate_regular(&before)?;
                        let complete = visitor(&path, Some(&mut file))?;
                        let after = fstat(&file)
                            .map_err(|error| syscall("restat Workspace discovery file", error))?;
                        if identity_fields(&before) != identity_fields(&after) {
                            return Err(WorkspaceFsError::ExpectedBaseConflict);
                        }
                        if !complete {
                            return Ok(false);
                        }
                    } else if !visitor(&path, None)? {
                        return Ok(false);
                    }
                }
                WorkspaceEntryKind::Symlink | WorkspaceEntryKind::Other => {}
            }
        }
        Ok(true)
    }

    pub(super) fn open_directory_handle(
        &self,
        directory: Option<&WorkspaceRelativePathV1>,
    ) -> Result<File, WorkspaceFsError> {
        self.revalidate_root()?;
        let path = match directory {
            Some(directory) => {
                validate_policy_path(directory)?;
                directory.as_str()
            }
            None => ".",
        };
        let directory: File = openat2(
            &self.root,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            SAFE_RESOLVE,
        )
        .map_err(|error| {
            if error == Errno::NOTDIR {
                map_not_directory_resolution(&self.root, path, "open Workspace directory")
            } else {
                map_resolution_error("open Workspace directory", error)
            }
        })?
        .into();
        let stat = fstat(&directory).map_err(|error| syscall("stat Workspace directory", error))?;
        validate_directory(&stat)?;
        if mount_id(&directory)? != self.root_mount_id {
            return Err(WorkspaceFsError::CrossDevice);
        }
        Ok(directory)
    }
}

struct DiscoveryEntry {
    name: OsString,
    kind: WorkspaceEntryKind,
}

struct DiscoveryIgnore {
    base: PathBuf,
    matcher: Gitignore,
}

fn open_discovery_directory_handle(
    workspace: &ManagedWorkspace,
    parent: &File,
    name: impl rustix::path::Arg + Copy,
) -> Result<File, WorkspaceFsError> {
    let directory: File = openat2(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
        SAFE_RESOLVE,
    )
    .map_err(|error| {
        if error == Errno::NOTDIR {
            map_not_directory_entry(parent, name, "open Workspace discovery directory")
        } else {
            map_resolution_error("open Workspace discovery directory", error)
        }
    })?
    .into();
    let stat =
        fstat(&directory).map_err(|error| syscall("stat Workspace discovery directory", error))?;
    validate_directory(&stat)?;
    if mount_id(&directory)? != workspace.root_mount_id {
        return Err(WorkspaceFsError::CrossDevice);
    }
    Ok(directory)
}

fn open_discovery_file_handle(
    parent: &File,
    name: impl rustix::path::Arg,
) -> Result<File, WorkspaceFsError> {
    let file: File = openat2(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
        SAFE_RESOLVE,
    )
    .map_err(|error| map_resolution_error("open Workspace discovery file", error))?
    .into();
    Ok(file)
}

fn read_discovery_ignore(
    directory: &File,
    relative_directory: &Path,
) -> Result<Option<DiscoveryIgnore>, WorkspaceFsError> {
    let owned = match openat2(
        directory,
        ".gitignore",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
        SAFE_RESOLVE,
    ) {
        Ok(owned) => owned,
        Err(Errno::NOENT | Errno::LOOP) => return Ok(None),
        Err(error) => {
            return Err(map_resolution_error("open Workspace .gitignore", error));
        }
    };
    let mut file: File = owned.into();
    let before = fstat(&file).map_err(|error| syscall("stat Workspace .gitignore", error))?;
    validate_regular(&before)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_DISCOVERY_IGNORE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| WorkspaceFsError::Io {
            operation: "read Workspace .gitignore",
            errno: error.raw_os_error().unwrap_or(-1),
        })?;
    if bytes.len() > MAX_DISCOVERY_IGNORE_BYTES {
        return Err(WorkspaceFsError::Io {
            operation: "read Workspace .gitignore",
            errno: Errno::INVAL.raw_os_error(),
        });
    }
    let after = fstat(&file).map_err(|error| syscall("restat Workspace .gitignore", error))?;
    if identity_fields(&before) != identity_fields(&after) {
        return Err(WorkspaceFsError::ExpectedBaseConflict);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| WorkspaceFsError::Io {
        operation: "parse Workspace .gitignore",
        errno: Errno::INVAL.raw_os_error(),
    })?;
    let mut builder = GitignoreBuilder::new(Path::new("."));
    for line in text.lines() {
        builder
            .add_line(None, line)
            .map_err(|_| WorkspaceFsError::Io {
                operation: "parse Workspace .gitignore",
                errno: Errno::INVAL.raw_os_error(),
            })?;
    }
    let matcher = builder.build().map_err(|_| WorkspaceFsError::Io {
        operation: "parse Workspace .gitignore",
        errno: Errno::INVAL.raw_os_error(),
    })?;
    Ok(Some(DiscoveryIgnore {
        base: relative_directory.to_path_buf(),
        matcher,
    }))
}

fn discovery_ignored(ignores: &[DiscoveryIgnore], path: &Path, is_dir: bool) -> bool {
    let mut ignored = false;
    for ignore in ignores {
        let candidate = path
            .strip_prefix(&ignore.base)
            .expect("discovery ignore scopes are ancestors of the visited path");
        match ignore
            .matcher
            .matched_path_or_any_parents(candidate, is_dir)
        {
            Match::Ignore(_) => ignored = true,
            Match::Whitelist(_) => ignored = false,
            Match::None => {}
        }
    }
    ignored
}

fn entry_kind(file_type: FileType) -> WorkspaceEntryKind {
    match file_type {
        FileType::RegularFile => WorkspaceEntryKind::File,
        FileType::Directory => WorkspaceEntryKind::Directory,
        FileType::Symlink => WorkspaceEntryKind::Symlink,
        _ => WorkspaceEntryKind::Other,
    }
}

fn hash_listing_field(hasher: &mut Sha256, field: &[u8]) {
    hasher.update(
        u64::try_from(field.len())
            .expect("listing version field length fits u64")
            .to_be_bytes(),
    );
    hasher.update(field);
}
