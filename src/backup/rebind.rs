use super::*;
use codepursuit_platform::ManagedWorkspace;
use codepursuit_protocol::SessionId;
use codepursuit_storage::{SessionDescriptor, SqliteRuntimeJournal};
use rustix::fs::{AtFlags, Dir, FileType, Mode, open, openat, statat};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;

// The archive carries one launch config for all main-database Sessions. Check
// the same binding as fork(), without requiring the writable projects online.
pub(super) fn backup_main(
    database: &Path,
    destination: &Path,
    config: &ProductConfig,
) -> Result<(), DataBackupError> {
    let expected = config
        .open_reference_directories_for_roots(&[])
        .and_then(|references| {
            crate::product::session_descriptor_with_roots(config, &references, &[])
        });
    if let Err(error) = &expected {
        let detail = match error {
            ProductError::ReferenceDirectories(_) => {
                "Check that the reference directories are accessible and do not overlap."
            }
            ProductError::ConfigurationSnapshot(_) => {
                "The session configuration snapshot is invalid."
            }
            _ => "Check the backup configuration.",
        };
        eprintln!(
            "Could not verify settings for --project-copy ({}). {detail} Keep the original configurations and test restoration before removing the originals.",
            error.code()
        );
    }
    let ids = std::iter::once(config.workspace_id())
        .chain(config.linked_workspace().map(|(id, _)| id))
        .collect::<Vec<_>>();
    let mut warned = false;
    SqliteRuntimeJournal::backup_with_session_bindings(database, destination, |id, saved, roots| {
        let reason = match saved {
            None => "no saved configuration".to_owned(),
            Some(saved) if !saved.provider_target().same_connection(config.provider_target()) => {
                "different provider connection".to_owned()
            }
            Some(saved) if let Ok(expected) = &expected && !saved.matches_binding(expected) => {
                different_settings(saved, expected)
            }
            Some(_) if roots.len() != ids.len()
                || roots.iter().any(|root| !ids.contains(&root.workspace_id())) => {
                "different workspace IDs".to_owned()
            }
            Some(_) => return,
        };
        if !warned {
            eprintln!(
                "The sessions below are history only with this backup configuration. Keep the matching config files.
To continue in a project copy, make a separate backup for each config before removing the originals.
  codepursuit backup --config <matching-config> --output <new-directory>"
            );
            warned = true;
        }
        eprintln!("  {:?} ({reason})", id.as_str());
    }).map_err(DataBackupError::Storage)
}

// Only name known settings. Snapshots may contain private paths and commands.
fn different_settings(saved: &SessionDescriptor, expected: &SessionDescriptor) -> String {
    let snapshot =
        |d: &SessionDescriptor| serde_json::from_str::<Value>(d.configuration_snapshot());
    if let (Ok(saved), Ok(expected)) = (snapshot(saved), snapshot(expected)) {
        let fields = [
            "builtin_policy",
            "instruction_policy",
            "instruction_exclusions",
            "linked_workspace",
            "reference_directories",
            "process_toolchains",
            "mcp_servers",
            "lsp_servers",
            "after_edit",
        ]
        .into_iter()
        .filter(|key| saved.get(*key) != expected.get(*key))
        .collect::<Vec<_>>();
        if !fields.is_empty() {
            return format!("different {}", fields.join(", "));
        }
    }
    "different session settings".to_owned()
}

/// Start a new conversation branch in copies of the writable workspaces.
/// The source Session retains its original descriptor and directory bindings.
pub struct RestoreProject {
    pub session: SessionId,
    pub fork: SessionId,
    pub project_copy: PathBuf,
    pub linked_copy: Option<PathBuf>,
}

impl RestoreProject {
    pub(super) fn prepare(
        &self,
        input: &Path,
        output: &Path,
        source: &ProductConfig,
        document: &mut Value,
    ) -> Result<(), DataBackupError> {
        let cwd = current_dir()?;
        let project = absolute_path(&self.project_copy, &cwd);
        let linked = self.linked_copy.as_ref().map(|p| absolute_path(p, &cwd));
        if source.linked_workspace().is_some() != linked.is_some() {
            return Err(DataBackupError::InvalidDataLayout(
                "Supply --linked-copy exactly when the backup has a linked workspace.",
            ));
        }
        for copy in std::iter::once(&project).chain(linked.as_ref()) {
            require_directory(copy)?;
            reject_overlap(input, copy)?;
            reject_overlap(output, copy)?;
            reject_saved_overlap(source.workspace_root(), copy)?;
            if let Some((_, original)) = source.linked_workspace() {
                reject_saved_overlap(original, copy)?;
            }
            for path in data_paths(source.database_path()) {
                reject_saved_overlap(&path, copy)?;
            }
        }
        set_config_path(document, "workspace_root", &project)?;
        if let Some(linked) = linked {
            set_config_path(&mut document["linked_workspace"], "root", &linked)?;
        }
        document["session_id"] = Value::String(self.fork.as_str().to_owned());
        Ok(())
    }

    pub(super) fn fork(
        &self,
        source: &ProductConfig,
        document: &Value,
        database: &Path,
    ) -> Result<(), DataBackupError> {
        let target = ProductConfig::from_json(&render_config(document))
            .map_err(DataBackupError::ProductConfig)?;
        let (workspace, linked) = target
            .open_writable_workspaces(None)
            .map_err(DataBackupError::ProductConfig)?;
        let roots = std::iter::once(workspace.as_ref())
            .chain(linked.as_deref())
            .collect::<Vec<_>>();
        let references = target
            .open_reference_directories_for_roots(&roots)
            .map_err(DataBackupError::ProductConfig)?;
        let descriptor = |config| {
            crate::product::session_descriptor_with_roots(config, &references, &roots)
                .map_err(DataBackupError::ProductConfig)
        };
        let original = descriptor(source)?;
        let restored = descriptor(&target)?;
        let bindings = roots
            .iter()
            .map(|w| w.binding().clone())
            .collect::<Vec<_>>();
        let mut journal = SqliteRuntimeJournal::open(database, self.session.clone())
            .map_err(DataBackupError::Storage)?;
        if !journal
            .session_descriptor()
            .is_some_and(|d| d.matches_binding(&original))
        {
            return Err(DataBackupError::InvalidDataLayout(
                "The saved Session does not match the backup configuration. Restore without --project-copy to inspect its history. To continue, use a backup made with the Session's matching configuration.",
            ));
        }
        journal
            .fork_for_restore(
                self.fork.clone(),
                &bindings,
                restored.configuration_snapshot(),
            )
            .map_err(DataBackupError::Storage)?;
        drop(journal);
        let fork = SqliteRuntimeJournal::open_read_only(database, self.fork.clone())
            .map_err(DataBackupError::Storage)?;
        for binding in &bindings {
            fork.verify_workspace_root_binding(binding)
                .map_err(DataBackupError::Storage)?;
        }
        if !fork
            .session_descriptor()
            .is_some_and(|d| d.matches_binding(&restored))
        {
            return Err(DataBackupError::Storage(
                SqliteJournalError::SessionDescriptorConflict,
            ));
        }
        Ok(())
    }
}

/// Compare every existing ancestor before creating any destination. Saved
/// paths alone cannot identify a workspace or a checkout that moved.
pub(super) fn check_locations(
    database: &Path,
    output: &Path,
    project: Option<&RestoreProject>,
) -> Result<(), DataBackupError> {
    let mut protected = BTreeSet::new();
    for root in SqliteRuntimeJournal::restore_workspace_identities(database)
        .map_err(DataBackupError::Storage)?
    {
        if let Some(id) = ManagedWorkspace::root_device_and_inode(&root) {
            protected.insert(id);
        }
    }
    for id in SqliteRuntimeJournal::restore_coding_directories(database)
        .map_err(DataBackupError::Storage)?
    {
        protected.insert((id.device, id.inode));
    }
    let copies = project
        .into_iter()
        .flat_map(|p| std::iter::once(p.project_copy.as_path()).chain(p.linked_copy.as_deref()));
    check_ancestors(&comparable_path(output, false)?, &protected)?;
    for copy in copies {
        let copy = comparable_path(copy, false)?;
        check_ancestors(parent_or_current(&copy), &protected)?;
        check_copy_tree(&copy, &protected)?;
    }
    Ok(())
}

fn check_directory(
    directory: &File,
    path: &Path,
    protected: &BTreeSet<(u64, u64)>,
) -> Result<(u64, u64), DataBackupError> {
    let meta = directory
        .metadata()
        .map_err(|e| io_error("inspect directory", path, e))?;
    let identity = (meta.dev(), meta.ino());
    if protected.contains(&identity) {
        return Err(DataBackupError::InvalidDataLayout(
            "Choose a separate location that does not overlap the original project or coding directories, even if they moved.",
        ));
    }
    if codepursuit_storage::has_cas_marker(directory)
        .map_err(|e| io_error("check content store marker in", path, e))?
    {
        return Err(DataBackupError::InvalidDataLayout(
            "Choose a separate location that does not overlap a CodePursuit content store.",
        ));
    }
    Ok(identity)
}

pub(crate) fn check_ancestors(
    path: &Path,
    protected: &BTreeSet<(u64, u64)>,
) -> Result<(), DataBackupError> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for ancestor in path.ancestors() {
        match open(ancestor, flags, Mode::empty()) {
            Ok(fd) => {
                check_directory(&File::from(fd), ancestor, protected)?;
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(io_error("inspect destination ancestor", ancestor, e.into())),
        }
    }
    Ok(())
}

// A moved original can also be *inside* the proposed copy. Only walk
// directories on explicit rebind, never through symlinks or on normal resume.
fn check_copy_tree(root: &Path, protected: &BTreeSet<(u64, u64)>) -> Result<(), DataBackupError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut path = root.to_path_buf();
    let mut seen = BTreeSet::new();
    let directory = File::from(
        open(root, flags, Mode::empty())
            .map_err(|e| io_error("open project copy", root, e.into()))?,
    );
    seen.insert(check_directory(&directory, root, protected)?);
    let mut stack =
        vec![Dir::new(directory).map_err(|e| io_error("read project copy", root, e.into()))?];
    while let Some(parent) = stack.last_mut() {
        let Some(entry) = parent.next() else {
            stack.pop();
            path.pop();
            continue;
        };
        let read_error = |e: rustix::io::Errno| io_error("read project copy", &path, e.into());
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let fd = parent.fd().map_err(read_error)?;
        let kind = match entry.file_type() {
            FileType::Unknown => FileType::from_raw_mode(
                statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(read_error)?
                    .st_mode,
            ),
            kind => kind,
        };
        if kind != FileType::Directory {
            continue;
        }
        path.push(OsStr::from_bytes(name.to_bytes()));
        let directory = File::from(
            openat(fd, name, flags, Mode::empty())
                .map_err(|e| io_error("open project directory", &path, e.into()))?,
        );
        if seen.insert(check_directory(&directory, &path, protected)?) {
            stack.push(
                Dir::new(directory)
                    .map_err(|e| io_error("read project directory", &path, e.into()))?,
            );
        } else {
            path.pop();
        }
    }
    Ok(())
}
