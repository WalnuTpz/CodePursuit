use crate::backup::{check_ancestors, reject_saved_overlap};
use crate::coding_child::{
    canonical_coding_child_session_id, coding_child_identity_from_id,
    validate_isolated_coding_grant,
};
use crate::data_directory::sibling_cas_root;
use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, ManagedMutationStatus, WorkspaceRelativePathV1,
};
use codepursuit_platform::ManagedWorkspace;
use codepursuit_protocol::{SessionId, WorkspaceId};
use codepursuit_storage::{DeleteChildKind, SqliteRuntimeJournal};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, open, openat};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Recorded edits for one isolated coding child, including after an offline restore.
pub struct CodingHistory {
    journal: SqliteRuntimeJournal,
    workspace_id: WorkspaceId,
    cas_root: PathBuf,
    protected_roots: Vec<PathBuf>,
    protected_directories: BTreeSet<(u64, u64)>,
}

impl CodingHistory {
    pub fn open(
        config: &crate::ProductConfig,
        parent: &SessionId,
        child: &SessionId,
    ) -> io::Result<Self> {
        let child = canonical_coding_child_session_id(child.as_str())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let database = config.database_path();
        let root = SqliteRuntimeJournal::open_read_only(database, parent.clone())
            .map_err(io::Error::other)?
            .background_coding_root(child.as_str())
            .map_err(|error| {
                io::Error::other(format!("Cannot verify this parent's coding grant. {error}"))
            })?
            .spec;
        let coding_data = config.child_database_root(DeleteChildKind::Coding);
        let child_database =
            coding_data.join(format!("{}.db", coding_child_identity_from_id(&child)));
        let inspect = |path: &Path| {
            fs::symlink_metadata(path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("Cannot inspect {}. {error}", path.display()),
                )
            })
        };
        if !inspect(&coding_data)?.is_dir() || !inspect(&child_database)?.is_file() {
            return Err(io::Error::other(
                "Expected a coding data directory and a regular child database without symlinks.",
            ));
        }
        let journal = SqliteRuntimeJournal::open_read_only(&child_database, child.clone())
            .map_err(io::Error::other)?;
        let descriptor = journal
            .session_descriptor()
            .ok_or_else(|| io::Error::other("The coding child has no saved Session descriptor."))?;
        validate_isolated_coding_grant(&child, parent, descriptor, &root)
            .map_err(io::Error::other)?;

        let bindings =
            SqliteRuntimeJournal::read_session_workspace_bindings(&child_database, &child)
                .map_err(io::Error::other)?;
        let [binding] = bindings.as_slice() else {
            return Err(io::Error::other(
                "Expected one isolated coding workspace binding.",
            ));
        };
        if !crate::child_data::workspace_matches(database, parent, Some(&root), &bindings)
            .map_err(io::Error::other)?
        {
            return Err(io::Error::other(
                "The saved coding workspace does not match the parent's grant.",
            ));
        }
        // The binding lookup uses a separate connection. Confirm it on the journal we keep.
        journal
            .verify_workspace_root_binding(binding)
            .map_err(io::Error::other)?;

        let mut protected_roots = vec![
            config.workspace_root().to_owned(),
            PathBuf::from(root.owner_container_path),
        ];
        protected_roots.extend(crate::backup::data_paths(database));
        protected_roots.extend(config.reference_directory_paths().map(Path::to_owned));
        if let Some((_, linked)) = config.linked_workspace() {
            protected_roots.push(linked.to_owned());
        }
        Ok(Self {
            journal,
            workspace_id: binding.workspace_id().clone(),
            cas_root: sibling_cas_root(&child_database),
            protected_roots,
            protected_directories: SqliteRuntimeJournal::read_session_workspace_bindings(
                database, parent,
            )
            .map_err(io::Error::other)?
            .iter()
            .filter_map(|binding| ManagedWorkspace::root_device_and_inode(binding.root_identity()))
            .chain(
                [root.owner_container_identity, root.root_identity].map(|id| (id.device, id.inode)),
            )
            .collect(),
        })
    }

    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn journal(&self) -> &SqliteRuntimeJournal {
        &self.journal
    }

    pub fn read_blob(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
        if reference.sensitivity() == CasSensitivity::Sensitive {
            return Err("This content is marked sensitive and cannot be extracted.".to_owned());
        }
        self.journal
            .read_cas_blob(&self.cas_root, reference)
            .map_err(|error| error.to_string())
    }

    /// Save one finalized write to a new file in an existing directory.
    pub fn save(&self, path: &str, mutation: &str, destination: &Path) -> io::Result<()> {
        let path = WorkspaceRelativePathV1::new(path)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let (record, status, _) = self
            .journal
            .projection()
            .managed_mutation_states()
            .find(|(record, _, _)| {
                record.workspace_id() == &self.workspace_id
                    && record.mutation_id().as_str() == mutation
                    && (record.relative_target() == &path
                        || record.move_destination() == Some(&path))
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "No matching mutation for this path. Choose an ID from this child's file history.",
                )
            })?;
        if status != ManagedMutationStatus::Finalized {
            return Err(io::Error::other(format!(
                "This change is {}. Only finalized writes can be saved.",
                crate::view::managed_mutation_status_label(status)
            )));
        }
        let proposed = record.proposed().ok_or_else(|| {
            io::Error::other(
                "For a delete or move, select an earlier finalized write to the original path.",
            )
        })?;
        let bytes = self.read_blob(proposed).map_err(io::Error::other)?;
        self.publish(destination, &bytes)
    }

    fn check_destination(&self, output: &Path) -> io::Result<()> {
        for root in &self.protected_roots {
            reject_saved_overlap(root, output).map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn publish(&self, destination: &Path, bytes: &[u8]) -> io::Result<()> {
        // Path::file_name strips trailing directory markers such as "/" and "/.".
        let raw = destination.as_os_str().as_encoded_bytes();
        let name = destination
            .file_name()
            .filter(|name| raw.ends_with(name.as_encoded_bytes()))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Choose a new file name.")
            })?;
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = File::from(open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let parent = fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))?;
        self.check_destination(&parent.join(name))?;
        check_ancestors(&parent, &self.protected_directories).map_err(io::Error::other)?;

        // Keep the file unnamed until it is complete. linkat never replaces an existing entry.
        let temporary = openat(
            &directory,
            ".",
            OFlags::TMPFILE | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| match error {
            rustix::io::Errno::OPNOTSUPP => io::Error::new(
                io::ErrorKind::Unsupported,
                "Choose a filesystem that supports anonymous temporary files (O_TMPFILE).",
            ),
            _ => error.into(),
        })?;
        let mut file = File::from(temporary);
        file.write_all(bytes)?;
        file.sync_all()?;
        linkat(
            CWD,
            format!("/proc/self/fd/{}", file.as_raw_fd()),
            &directory,
            name,
            AtFlags::SYMLINK_FOLLOW,
        )
        .map_err(|error| match error {
            rustix::io::Errno::EXIST => io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The destination already exists. Choose a new file name.",
            ),
            _ => error.into(),
        })?;
        directory.sync_all().map_err(|error| {
            io::Error::other(format!(
                "Published {}. Parent directory sync failed. Inspect the file before retrying. {error}",
                destination.display()
            ))
        })
    }
}
