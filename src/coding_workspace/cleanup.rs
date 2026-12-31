//! The directory name records how far a release got, including after a crash.
//! A root under review can still be restored. A deleting root may be incomplete.
use super::*;
use std::io::Read;

pub(super) struct ReleaseRoot {
    pub(super) container: File,
    pub(super) handle: File,
    pub(super) path: PathBuf,
    original: String,
    name: String,
}

impl ReleaseRoot {
    pub(super) fn deleting(&self) -> bool {
        self.name.ends_with(".deleting")
    }

    pub(super) fn recovery_path(&self) -> PathBuf {
        if self.deleting() {
            self.path.clone()
        } else {
            self.path.with_file_name(&self.original)
        }
    }

    pub(super) fn verify(&self, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
        check_root(&open_child(&self.container, &self.name)?, spec)
    }

    fn relocate(&mut self, spec: &BackgroundCodingRootSpec, name: String) -> io::Result<()> {
        self.verify(spec)?;
        renameat_with(
            &self.container,
            self.name.as_str(),
            &self.container,
            name.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        self.path.set_file_name(&name);
        self.name = name;
        self.verify(spec)?;
        self.container.sync_all()
    }

    pub(super) fn detach(&mut self, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
        if self.name == self.original {
            #[cfg(test)]
            release_hooks::before_detach();
            self.relocate(spec, format!(".{}.checking", self.original))?;
        }
        Ok(())
    }

    pub(super) fn restore(&mut self, spec: &BackgroundCodingRootSpec) -> io::Result<bool> {
        if self.deleting() {
            return Ok(false);
        }
        if self.name != self.original {
            self.relocate(spec, self.original.clone())?;
        } else {
            self.verify(spec)?;
            self.container.sync_all()?;
        }
        Ok(true)
    }

    pub(super) fn start_deleting(&mut self, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
        // A previous error may have given the user this directory's path.
        // Never reuse it for another pass, even after multiple interruptions.
        let mut bytes = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let attempt = u128::from_ne_bytes(bytes);
        self.relocate(
            spec,
            format!(".{}.release-{attempt:032x}.deleting", self.original),
        )
    }

    pub(super) fn held_name(&self) -> String {
        format!("{}.held", self.name)
    }

    pub(super) fn finish(&self, spec: &BackgroundCodingRootSpec) -> io::Result<()> {
        self.verify(spec)?;
        baseline::remove(&self.container, spec)?;
        unlinkat(&self.container, self.name.as_str(), AtFlags::REMOVEDIR)?;
        self.container.sync_all()
    }
}

/// Only the earlier two stages guarantee that no unlink has been attempted.
/// The caller holds both owner locks and has checked the child's grant.
pub(crate) fn restore_unstarted_release(
    database: &Path,
    root: &BackgroundCodingRoot,
) -> io::Result<bool> {
    match release_root(database, root)? {
        Some(mut target) => target.restore(&root.spec),
        None => Ok(false),
    }
}

pub(super) fn release_root(
    database: &Path,
    root: &BackgroundCodingRoot,
) -> io::Result<Option<ReleaseRoot>> {
    if root.lifetime == BackgroundCodingRootLifetime::Released {
        return Ok(None);
    }
    if root.lifetime == BackgroundCodingRootLifetime::OutcomeUnknown {
        return Err(invalid(
            "coding workspace has unresolved execution ownership",
        ));
    }
    let (path, container) = bound_container(database, &root.spec)?;
    let child = SessionId::new(root.spec.child_session_id.clone()).map_err(invalid)?;
    let (staging, published) = root_names(&child)?;
    let (original, alternate) = match root.setup_phase {
        BackgroundCodingSetupPhase::Allocated | BackgroundCodingSetupPhase::Prepared => {
            (staging, published)
        }
        BackgroundCodingSetupPhase::Published | BackgroundCodingSetupPhase::ChildBound => {
            (published, staging)
        }
    };
    let mut names = vec![
        format!(".{original}.deleting"),
        format!(".{original}.checking"),
        original.clone(),
    ];
    // A crash can leave a single entry outside the tree between rename and
    // verification. It was never safe to discard that entry on a later pass.
    let prefix = format!(".{original}.release-");
    for entry in Dir::read_from(&container)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        if name.ends_with(".deleting.held") {
            return Err(invalid(format!(
                "Release stopped with an unverified entry at {:?}. Move it to a safe location before retrying.",
                path.join(name)
            )));
        }
        if name.ends_with(".deleting") {
            names.push(name.to_owned());
        }
    }
    let mut found = None;
    for name in names {
        let handle = match open_child(&container, &name) {
            Ok(handle) => handle,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(invalid(format!(
                    "Could not open {:?}: {error}",
                    path.join(name)
                )));
            }
        };
        if let Some((previous, _)) = &found {
            return Err(invalid(format!(
                "Workspace paths conflict. Inspect {:?} and {:?} and move the unexpected directory aside before retrying.",
                path.join(previous),
                path.join(&name)
            )));
        }
        found = Some((name, handle));
    }
    let Some((name, handle)) = found else {
        match statat(&container, alternate.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {
                container.sync_all()?;
                return Ok(None);
            }
            Ok(_) => {
                return Err(invalid(
                    "coding workspace publication differs from the confirmed stage",
                ));
            }
            Err(error) => return Err(error.into()),
        }
    };
    check_root(&handle, &root.spec)?;
    Ok(Some(ReleaseRoot {
        container,
        path: path.join(&name),
        original,
        name,
        handle,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_check_never_overwrites_a_recreated_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("parent.db");
        let (allocation, mut root) = super::super::tests::allocated(&database);
        let original = allocation.workspace.root_path();
        fs::write(original.join("result"), "original").unwrap();
        root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
        let mut target = release_root(&database, &root).unwrap().unwrap();
        target.detach(&root.spec).unwrap();
        fs::create_dir(original).unwrap();
        fs::write(original.join("result"), "editor").unwrap();
        assert!(target.restore(&root.spec).is_err());
        let error = restore_unstarted_release(&database, &root).unwrap_err();
        assert!(error.to_string().contains(target.path.to_str().unwrap()));
        assert_eq!(fs::read(target.path.join("result")).unwrap(), b"original");
        assert_eq!(fs::read(original.join("result")).unwrap(), b"editor");
        fs::rename(original, temp.path().join("saved")).unwrap();
        assert!(restore_unstarted_release(&database, &root).unwrap());
        assert_eq!(fs::read(original.join("result")).unwrap(), b"original");
        assert_eq!(
            fs::read(temp.path().join("saved/result")).unwrap(),
            b"editor"
        );
    }
}
