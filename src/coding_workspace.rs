use crate::coding_child::{canonical_coding_child_session_id, coding_child_identity_from_id};
use codepursuit_platform::ManagedWorkspace;
use codepursuit_protocol::{SessionId, WorkspaceId};
use codepursuit_storage::{
    BackgroundCodingFileIdentity, BackgroundCodingRoot, BackgroundCodingRootLifetime,
    BackgroundCodingRootSpec, BackgroundCodingSetupPhase,
};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, mkdirat, open, openat, renameat_with,
    statat, unlinkat,
};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod baseline;
mod cleanup;
mod release;
#[cfg(test)]
pub(crate) mod release_hooks;
pub(crate) use cleanup::restore_unstarted_release;
use cleanup::{ReleaseRoot, release_root};
pub(crate) use release::{ReleasePreview, release_preview, remove_checked};

pub(crate) struct AllocatedCodingWorkspace {
    pub(crate) workspace: ManagedWorkspace,
    pub(crate) container_path: PathBuf,
    pub(crate) container_identity: BackgroundCodingFileIdentity,
    pub(crate) root_identity: BackgroundCodingFileIdentity,
}

#[derive(Debug)]
pub(crate) struct CodingWorkspacePublishError {
    pub(crate) published: bool,
    pub(crate) source: io::Error,
}

impl std::fmt::Display for CodingWorkspacePublishError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "could not confirm coding workspace publication: {}",
            self.source
        )
    }
}

impl std::error::Error for CodingWorkspacePublishError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::other(message.to_string())
}

fn container_path(database: &Path) -> io::Result<PathBuf> {
    let derived = database.with_added_extension("coding-roots");
    let parent = derived
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(fs::canonicalize(parent)?.join(
        derived
            .file_name()
            .ok_or_else(|| invalid("coding data path has no file name"))?,
    ))
}

fn root_names(child: &SessionId) -> io::Result<(String, String)> {
    let child = canonical_coding_child_session_id(child.as_str()).map_err(invalid)?;
    let name = coding_child_identity_from_id(&child).to_owned();
    Ok((format!("{name}.preparing"), name))
}

fn directory(path: &Path) -> io::Result<File> {
    open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io::Error::from)
}

fn identity(file: &File) -> io::Result<BackgroundCodingFileIdentity> {
    let metadata = file.metadata()?;
    Ok(BackgroundCodingFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: u64::from(metadata.mode()),
        uid: u64::from(metadata.uid()),
    })
}

fn bound_container(
    database: &Path,
    spec: &BackgroundCodingRootSpec,
) -> io::Result<(PathBuf, File)> {
    let path = container_path(database)?;
    if path != Path::new(&spec.owner_container_path) {
        let legacy = path.with_extension("").with_extension("coding-workspaces");
        if legacy == Path::new(&spec.owner_container_path) {
            return Err(invalid(
                "This older coding workspace may be shared by databases with the same name. Keep the original directory and copy the files before continuing.",
            ));
        }
        return Err(invalid(
            "coding workspace belongs to the original data group, not this restored data group",
        ));
    }
    let file = directory(&path)?;
    if identity(&file)? != spec.owner_container_identity {
        return Err(invalid("coding workspace container identity changed"));
    }
    Ok((path, file))
}

pub(crate) fn validate_coding_workspace_owner(
    database: &Path,
    spec: &BackgroundCodingRootSpec,
) -> io::Result<()> {
    bound_container(database, spec).map(|_| ())
}

fn open_child(container: &File, name: &str) -> io::Result<File> {
    openat(
        container,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io::Error::from)
}

fn check_root(root: &File, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
    if identity(root)? != spec.root_identity {
        return Err(invalid("coding workspace root identity changed"));
    }
    Ok(())
}

pub(crate) fn allocate_coding_workspace(
    database: &Path,
    child: &SessionId,
    workspace_id: &WorkspaceId,
) -> io::Result<AllocatedCodingWorkspace> {
    let path = container_path(database)?;
    if path.to_str().is_none() {
        return Err(invalid("coding workspace container path is not UTF-8"));
    }
    let parent = directory(path.parent().expect("derived container has a parent"))?;
    match mkdirat(
        &parent,
        path.file_name().expect("derived container has a name"),
        Mode::from_raw_mode(0o700),
    ) {
        Ok(()) => parent.sync_all()?,
        Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let container = directory(&path)?;
    let (staging, published) = root_names(child)?;
    match statat(&container, published.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Err(invalid("coding workspace already exists")),
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    mkdirat(&container, staging.as_str(), Mode::from_raw_mode(0o700))?;
    let result: io::Result<_> = (|| {
        let root = open_child(&container, &staging)?;
        root.sync_all()?;
        container.sync_all()?;
        let workspace =
            ManagedWorkspace::open(path.join(&staging), workspace_id.clone()).map_err(invalid)?;
        Ok(AllocatedCodingWorkspace {
            workspace,
            container_path: path,
            container_identity: identity(&container)?,
            root_identity: identity(&root)?,
        })
    })();
    match result {
        Ok(allocation) => Ok(allocation),
        Err(error) => {
            // This directory is still empty and has not been admitted to a task.
            let cleanup = unlinkat(&container, staging.as_str(), AtFlags::REMOVEDIR)
                .map_err(io::Error::from)
                .and_then(|()| container.sync_all());
            match cleanup {
                Ok(()) => Err(error),
                Err(cleanup) => Err(invalid(format!(
                    "{error}; empty coding root cleanup also failed: {cleanup}"
                ))),
            }
        }
    }
}

pub(crate) fn publish_coding_workspace(
    database: &Path,
    spec: &BackgroundCodingRootSpec,
) -> Result<ManagedWorkspace, CodingWorkspacePublishError> {
    let mut published = false;
    let result: io::Result<_> = (|| {
        let (path, container) = bound_container(database, spec)?;
        let child = SessionId::new(spec.child_session_id.clone()).map_err(invalid)?;
        let (staging, destination) = root_names(&child)?;
        let prepared = open_child(&container, &staging)?;
        check_root(&prepared, spec)?;
        baseline::record(&container, &prepared, spec)?;
        check_root(&open_child(&container, &staging)?, spec)?;
        renameat_with(
            &container,
            staging.as_str(),
            &container,
            destination.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        published = true;
        container.sync_all()?;
        let workspace_id = WorkspaceId::new(spec.workspace_id.clone()).map_err(invalid)?;
        let root = open_child(&container, &destination)?;
        check_root(&root, spec)?;
        ManagedWorkspace::open(path.join(destination), workspace_id).map_err(invalid)
    })();
    result.map_err(|source| CodingWorkspacePublishError { published, source })
}

/// Only a known uncommitted admission may discard this still-empty allocation.
pub(crate) fn discard_unadmitted_coding_workspace(
    database: &Path,
    spec: &BackgroundCodingRootSpec,
) -> io::Result<()> {
    let (_, container) = bound_container(database, spec)?;
    let child = SessionId::new(spec.child_session_id.clone()).map_err(invalid)?;
    let (staging, _) = root_names(&child)?;
    let root = match open_child(&container, &staging) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return container.sync_all(),
        Err(error) => return Err(error),
    };
    check_root(&root, spec)?;
    unlinkat(&container, staging.as_str(), AtFlags::REMOVEDIR)?;
    container.sync_all()
}

pub(crate) fn open_coding_workspace(
    database: &Path,
    root: &BackgroundCodingRoot,
) -> io::Result<ManagedWorkspace> {
    if root.setup_phase != BackgroundCodingSetupPhase::ChildBound
        || root.lifetime != BackgroundCodingRootLifetime::Retained
    {
        return Err(invalid(
            "coding workspace is not a retained, bound child root",
        ));
    }
    let (path, container) = bound_container(database, &root.spec)?;
    let child = SessionId::new(root.spec.child_session_id.clone()).map_err(invalid)?;
    let (_, name) = root_names(&child)?;
    check_root(&open_child(&container, &name)?, &root.spec)?;
    let workspace_id = WorkspaceId::new(root.spec.workspace_id.clone()).map_err(invalid)?;
    ManagedWorkspace::open(path.join(name), workspace_id).map_err(invalid)
}

/// Session deletion has no authority to discard an unconfirmed coding result.
pub(crate) fn remove_coding_workspace(
    database: &Path,
    root: &BackgroundCodingRoot,
) -> io::Result<bool> {
    release::remove_after_parent_delete(database, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_storage::{
        BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat,
    };
    use std::os::unix::fs::symlink;

    pub(super) fn allocated(database: &Path) -> (AllocatedCodingWorkspace, BackgroundCodingRoot) {
        let child = SessionId::new("coding-0123456789abcdef01234567").unwrap();
        let workspace_id = WorkspaceId::new("isolated-fixture").unwrap();
        let allocated = allocate_coding_workspace(database, &child, &workspace_id).unwrap();
        let root = BackgroundCodingRoot {
            spec: BackgroundCodingRootSpec {
                child_session_id: child.as_str().to_owned(),
                root_owner_task_id: "original-task".into(),
                base_commit: "a".repeat(40),
                object_format: BackgroundCodingObjectFormat::Sha1,
                materialization_policy: BackgroundCodingMaterializationPolicy {
                    autocrlf: "false".into(),
                    eol: "lf".into(),
                    safecrlf: "false".into(),
                    check_roundtrip_encoding: "SHIFT-JIS".into(),
                },
                owner_container_path: allocated.container_path.to_str().unwrap().into(),
                owner_container_identity: allocated.container_identity.clone(),
                workspace_id: workspace_id.as_str().to_owned(),
                root_identity: allocated.root_identity.clone(),
            },
            setup_phase: BackgroundCodingSetupPhase::Allocated,
            lifetime: BackgroundCodingRootLifetime::Retained,
            created_at_milliseconds: 1,
            updated_at_milliseconds: 1,
        };
        (allocated, root)
    }

    #[test]
    fn publication_and_release_preserve_root_identity_and_do_not_follow_links() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("main.db");
        let (allocation, mut root) = allocated(&database);
        let outside = temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"outside bytes").unwrap();
        symlink(&outside, allocation.workspace.root_path().join("reference")).unwrap();
        let workspace = publish_coding_workspace(&database, &root.spec).unwrap();
        assert_eq!(workspace.binding(), allocation.workspace.binding());
        assert!(!allocation.workspace.root_path().exists());
        root.setup_phase = BackgroundCodingSetupPhase::ChildBound;
        assert_eq!(
            open_coding_workspace(&database, &root).unwrap().binding(),
            workspace.binding()
        );
        root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
        let preview = release_preview(&database, &root).unwrap().unwrap();
        assert!(remove_coding_workspace(&database, &root).is_err());
        assert!(remove_checked(&database, &root, Some(&preview.token)).unwrap());
        assert!(!workspace.root_path().exists());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"outside bytes");
        assert!(!remove_coding_workspace(&database, &root).unwrap());
    }

    #[test]
    fn databases_with_the_same_stem_keep_distinct_coding_workspaces() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("main.db");
        let sibling = temporary.path().join("main.sqlite");
        let (first, original) = allocated(&database);
        let (second, _) = allocated(&sibling);
        assert_ne!(first.container_path, second.container_path);
        let file = first.workspace.root_path().join("keep");
        fs::write(&file, b"original").unwrap();
        assert!(remove_coding_workspace(&sibling, &original).is_err());
        assert_eq!(fs::read(file).unwrap(), b"original");
        let legacy = temporary.path().join("main.coding-workspaces");
        fs::rename(&first.container_path, &legacy).unwrap();
        // A former main.db must not share the container of a new main.
        let (bare, _) = allocated(&temporary.path().join("main"));
        assert_ne!(bare.container_path, legacy);
        let mut previous = original;
        previous.spec.owner_container_path = legacy.to_str().unwrap().to_owned();
        for path in [database, sibling] {
            let error = remove_coding_workspace(&path, &previous).unwrap_err();
            assert!(
                error.to_string().contains("older coding workspace"),
                "{error}"
            );
        }
        let root = first.workspace.root_path().file_name().unwrap();
        assert_eq!(
            fs::read(legacy.join(root).join("keep")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn restored_data_and_replaced_root_cannot_claim_original_workspace() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("main.db");
        let (allocation, mut root) = allocated(&database);
        fs::write(allocation.workspace.root_path().join("keep"), b"original").unwrap();
        let restore = temporary.path().join("restore");
        fs::create_dir(&restore).unwrap();
        let error = remove_coding_workspace(&restore.join("main.db"), &root).unwrap_err();
        assert!(error.to_string().contains("original data group"));
        let saved = temporary.path().join("moved-original");
        fs::rename(allocation.workspace.root_path(), &saved).unwrap();
        fs::create_dir(allocation.workspace.root_path()).unwrap();
        fs::write(
            allocation.workspace.root_path().join("keep"),
            b"replacement",
        )
        .unwrap();
        assert!(
            remove_coding_workspace(&database, &root)
                .unwrap_err()
                .to_string()
                .contains("identity changed")
        );
        assert_eq!(fs::read(saved.join("keep")).unwrap(), b"original");
        assert_eq!(
            fs::read(allocation.workspace.root_path().join("keep")).unwrap(),
            b"replacement"
        );
        root.lifetime = BackgroundCodingRootLifetime::OutcomeUnknown;
        assert!(
            remove_coding_workspace(&database, &root)
                .unwrap_err()
                .to_string()
                .contains("unresolved execution ownership")
        );
    }

    #[test]
    fn publication_refuses_existing_destination_before_rename() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("main.db");
        let (allocation, root) = allocated(&database);
        let destination = allocation.container_path.join("0123456789abcdef01234567");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), b"existing destination").unwrap();
        let error = publish_coding_workspace(&database, &root.spec).unwrap_err();
        assert!(!error.published);
        assert!(allocation.workspace.root_path().exists());
        assert_eq!(
            fs::read(destination.join("keep")).unwrap(),
            b"existing destination"
        );
    }

    #[test]
    fn discard_unadmitted_only_removes_the_original_empty_allocation() {
        let temporary = tempfile::tempdir().unwrap();
        let database = temporary.path().join("main.db");
        let (allocation, root) = allocated(&database);
        let unexpected = allocation.workspace.root_path().join("unexpected");
        fs::write(&unexpected, b"preserve actual contents").unwrap();
        assert!(discard_unadmitted_coding_workspace(&database, &root.spec).is_err());
        assert_eq!(fs::read(&unexpected).unwrap(), b"preserve actual contents");
        fs::remove_file(unexpected).unwrap();
        discard_unadmitted_coding_workspace(&database, &root.spec).unwrap();
        assert!(!allocation.workspace.root_path().exists());
    }

    #[test]
    fn allocation_rejects_unrepresentable_canonical_parent_before_creating_container() {
        use std::os::unix::ffi::OsStrExt;
        let temporary = tempfile::tempdir().unwrap();
        let raw_parent = temporary.path().join(OsStr::from_bytes(b"raw-\xff"));
        fs::create_dir(&raw_parent).unwrap();
        let alias = temporary.path().join("utf8-alias");
        symlink(&raw_parent, &alias).unwrap();
        let database = alias.join("main.db");
        let error = allocate_coding_workspace(
            &database,
            &SessionId::new("coding-0123456789abcdef01234567").unwrap(),
            &WorkspaceId::new("isolated-fixture").unwrap(),
        )
        .err()
        .expect("canonical path cannot be stored in root metadata");
        assert!(error.to_string().contains("not UTF-8"));
        assert!(!raw_parent.join("main.db.coding-roots").exists());
    }
}
