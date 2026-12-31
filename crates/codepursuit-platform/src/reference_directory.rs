use super::{ManagedWorkspace, WorkspaceFsError};
use codepursuit_core::PlatformFileIdentityV1;
use codepursuit_protocol::WorkspaceId;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// An explicitly selected, opened reference root. It shares the existing
/// anchored reader and is only passed to operations that intentionally grant
/// reference access.
#[derive(Debug, Clone)]
pub struct ReferenceDirectory {
    id: String,
    reader: Arc<ManagedWorkspace>,
}

#[derive(Debug)]
pub enum ReferenceDirectoryError {
    InvalidId(String),
    RootPathNotAbsolute(PathBuf),
    DuplicateId(String),
    DuplicateWorkspaceId(String),
    WorkspaceRootsOverlap {
        workspace_id: String,
        other_workspace_id: String,
        workspace_path: PathBuf,
        other_workspace_path: PathBuf,
    },
    OverlappingRoots {
        reference_id: String,
        reference_path: PathBuf,
        other_path: PathBuf,
    },
    Workspace(WorkspaceFsError),
    Io {
        operation: &'static str,
        source: std::io::Error,
    },
}

impl ReferenceDirectory {
    /// Open an absolute directory once and retain the existing confined reader
    /// for its lifetime. IDs are also used as one guest path segment.
    pub fn open(
        id: impl Into<String>,
        root_path: impl AsRef<Path>,
    ) -> Result<Self, ReferenceDirectoryError> {
        let id = id.into();
        if !valid_reference_id(&id) {
            return Err(ReferenceDirectoryError::InvalidId(id));
        }
        let root_path = root_path.as_ref();
        if !root_path.is_absolute() {
            return Err(ReferenceDirectoryError::RootPathNotAbsolute(
                root_path.to_path_buf(),
            ));
        }
        let workspace_id = WorkspaceId::new(format!("reference-{id}"))
            .expect("validated reference id produces a non-empty WorkspaceId");
        let reader = ManagedWorkspace::open(root_path, workspace_id)
            .map_err(ReferenceDirectoryError::Workspace)?;
        Ok(Self {
            id,
            reader: Arc::new(reader),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the absolute path supplied by trusted local configuration.
    /// Reads must continue through `reader()` so they remain anchored.
    pub fn root_path(&self) -> &Path {
        self.reader.root_path()
    }

    /// Returns the durable root identity to store in the canonical Session
    /// snapshot. Its canonical bytes are available from `as_bytes()`.
    pub fn root_identity(&self) -> &PlatformFileIdentityV1 {
        self.reader.binding().root_identity()
    }

    /// The existing reader provides the confined bounded reads and discovery
    /// traversal used by reference tools.
    pub fn reader(&self) -> &ManagedWorkspace {
        &self.reader
    }

    pub(crate) fn root_file(&self) -> &File {
        &self.reader.root
    }

    pub(crate) fn revalidate_root(&self) -> Result<(), WorkspaceFsError> {
        self.reader.revalidate_root()
    }

    pub(crate) fn opened_root_path(&self) -> Result<PathBuf, ReferenceDirectoryError> {
        opened_path(self.root_file(), "resolve opened reference directory")
    }
}

/// Reject the same root and obvious parent/child path overlaps. The comparison
/// uses identities and paths resolved from the opened root handles; it does
/// not enumerate mount namespaces or infer other aliases.
pub fn reject_reference_overlaps(
    workspace: &ManagedWorkspace,
    references: &[ReferenceDirectory],
) -> Result<(), ReferenceDirectoryError> {
    reject_workspace_overlaps(&[workspace], references)
}

/// Reject duplicate workspace IDs and any identity or path overlap among selected writable
/// workspaces and read-only references. The check uses opened root identities and paths, so a
/// caller cannot distinguish aliases by supplying different lexical spellings.
pub fn reject_workspace_overlaps(
    workspaces: &[&ManagedWorkspace],
    references: &[ReferenceDirectory],
) -> Result<(), ReferenceDirectoryError> {
    if workspaces.len() <= 1 && references.is_empty() {
        for workspace in workspaces {
            workspace
                .revalidate_root()
                .map_err(ReferenceDirectoryError::Workspace)?;
        }
        return Ok(());
    }

    let mut workspace_ids = std::collections::BTreeSet::new();
    let mut opened_workspaces: Vec<(String, PlatformFileIdentityV1, PathBuf)> =
        Vec::with_capacity(workspaces.len());

    for workspace in workspaces {
        workspace
            .revalidate_root()
            .map_err(ReferenceDirectoryError::Workspace)?;
        let workspace_id = workspace.binding().workspace_id().as_str().to_owned();
        if !workspace_ids.insert(workspace_id.clone()) {
            return Err(ReferenceDirectoryError::DuplicateWorkspaceId(workspace_id));
        }
        let workspace_path = opened_path(&workspace.root, "resolve opened Workspace root")?;
        for (other_workspace_id, other_identity, other_path) in &opened_workspaces {
            if roots_overlap(
                workspace.binding().root_identity(),
                &workspace_path,
                other_identity,
                other_path,
            ) {
                return Err(ReferenceDirectoryError::WorkspaceRootsOverlap {
                    workspace_id,
                    other_workspace_id: other_workspace_id.clone(),
                    workspace_path,
                    other_workspace_path: other_path.clone(),
                });
            }
        }
        opened_workspaces.push((
            workspace_id,
            workspace.binding().root_identity().clone(),
            workspace_path,
        ));
    }

    let mut seen_ids = std::collections::BTreeSet::new();
    let mut opened: Vec<(PlatformFileIdentityV1, PathBuf)> = Vec::with_capacity(references.len());

    for reference in references {
        if !seen_ids.insert(reference.id()) {
            return Err(ReferenceDirectoryError::DuplicateId(
                reference.id().to_owned(),
            ));
        }
        reference
            .revalidate_root()
            .map_err(ReferenceDirectoryError::Workspace)?;
        let reference_path = reference.opened_root_path()?;
        for (_, workspace_identity, workspace_path) in &opened_workspaces {
            if roots_overlap(
                reference.root_identity(),
                &reference_path,
                workspace_identity,
                workspace_path,
            ) {
                return Err(ReferenceDirectoryError::OverlappingRoots {
                    reference_id: reference.id().to_owned(),
                    reference_path,
                    other_path: workspace_path.clone(),
                });
            }
        }
        for (other_identity, other_path) in &opened {
            if roots_overlap(
                reference.root_identity(),
                &reference_path,
                other_identity,
                other_path,
            ) {
                return Err(ReferenceDirectoryError::OverlappingRoots {
                    reference_id: reference.id().to_owned(),
                    reference_path,
                    other_path: other_path.clone(),
                });
            }
        }
        opened.push((reference.root_identity().clone(), reference_path));
    }
    Ok(())
}

fn roots_overlap(
    left_identity: &PlatformFileIdentityV1,
    left_path: &Path,
    right_identity: &PlatformFileIdentityV1,
    right_path: &Path,
) -> bool {
    left_identity == right_identity
        || left_path.starts_with(right_path)
        || right_path.starts_with(left_path)
}

fn opened_path(file: &File, operation: &'static str) -> Result<PathBuf, ReferenceDirectoryError> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|source| ReferenceDirectoryError::Io { operation, source })
}

fn valid_reference_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

impl fmt::Display for ReferenceDirectoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId(id) => write!(formatter, "invalid reference directory ID {id:?}"),
            Self::RootPathNotAbsolute(path) => write!(
                formatter,
                "reference directory path is not absolute: {}",
                path.display()
            ),
            Self::DuplicateId(id) => write!(formatter, "duplicate reference directory ID {id:?}"),
            Self::DuplicateWorkspaceId(id) => write!(formatter, "duplicate Workspace ID {id:?}"),
            Self::WorkspaceRootsOverlap {
                workspace_id,
                other_workspace_id,
                workspace_path,
                other_workspace_path,
            } => write!(
                formatter,
                "Workspace roots {workspace_id:?} and {other_workspace_id:?} overlap ({} and {})",
                workspace_path.display(),
                other_workspace_path.display()
            ),
            Self::OverlappingRoots {
                reference_id,
                reference_path,
                other_path,
            } => write!(
                formatter,
                "reference directory {reference_id:?} overlaps another root ({} and {})",
                reference_path.display(),
                other_path.display()
            ),
            Self::Workspace(error) => write!(formatter, "source root: {error}"),
            Self::Io { operation, source } => write!(formatter, "{operation}: {source}"),
        }
    }
}

impl Error for ReferenceDirectoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
