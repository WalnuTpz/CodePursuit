use super::*;
use rustix::fs::{ResolveFlags, Stat, fstat, openat2, readlinkat};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;

#[derive(Debug)]
pub(crate) struct ReleasePreview {
    pub(crate) summary: String,
    pub(crate) token: String,
}

#[derive(Clone, Copy)]
enum ReleaseCheck<'a> {
    Task(Option<&'a str>),
    ParentCleanup,
}

fn version(stat: &Stat) -> [u64; 9] {
    [
        stat.st_dev,
        stat.st_ino,
        stat.st_ctime as u64,
        stat.st_ctime_nsec,
        stat.st_size as u64,
        u64::from(stat.st_mode),
        stat.st_nlink,
        u64::from(stat.st_uid),
        u64::from(stat.st_gid),
    ]
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

pub(super) struct Entry {
    pub(super) digest: [u8; 32],
    version: [u64; 9],
}

fn open_entry(directory: &File, name: &OsStr, extra: OFlags) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    Ok(File::from(openat2(
        directory,
        name,
        flags | extra,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?))
}

fn entry_digest(directory: &File, name: &OsStr, stat: &Stat) -> io::Result<[u8; 32]> {
    let mut content = Sha256::new();
    content.update(stat.st_mode.to_be_bytes());
    content.update(stat.st_uid.to_be_bytes());
    content.update(stat.st_gid.to_be_bytes());
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Symlink => {
            let link = readlinkat(directory, name, Vec::new())?;
            content.update(link.to_bytes());
        }
        FileType::RegularFile => {
            let mut file = open_entry(directory, name, OFlags::empty())?;
            if version(&fstat(&file)?) != version(stat) {
                return Err(invalid(format!(
                    "entry changed during inspection: {name:?}"
                )));
            }
            io::copy(&mut file, &mut content)?;
        }
        _ => {} // Never open a device, FIFO or socket to read it.
    }
    Ok(content.finalize().into())
}

// Hash the deletion set, including ignored entries and Git's own objects, refs and index.
// Raw names distinguish non-UTF-8 paths. Link contents are the target string itself.
#[derive(Default)]
pub(super) struct Inventory {
    hash: Sha256,
    pub(super) entries: BTreeMap<PathBuf, Entry>,
}

impl Inventory {
    fn visit(&mut self, directory: &File, path: &Path) -> io::Result<()> {
        let before = version(&fstat(directory)?);
        let mut names = Vec::new();
        for entry in Dir::read_from(directory)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                names.push(OsString::from(OsStr::from_bytes(name)));
            }
        }
        names.sort_unstable();
        for name in names {
            let relative = path.join(&name);
            let stat = statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW)?;
            field(&mut self.hash, relative.as_os_str().as_bytes());
            for value in version(&stat) {
                self.hash.update(value.to_be_bytes());
            }
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let child = open_entry(directory, &name, OFlags::DIRECTORY)?;
                if version(&fstat(&child)?) != version(&stat) {
                    return Err(invalid(format!(
                        "entry changed during inspection: {relative:?}"
                    )));
                }
                self.visit(&child, &relative)?;
            }
            let digest = entry_digest(directory, &name, &stat)?;
            self.hash.update(digest);
            self.entries.insert(
                relative.clone(),
                Entry {
                    digest,
                    version: version(&stat),
                },
            );
            if version(&statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW)?) != version(&stat) {
                return Err(invalid(format!(
                    "entry changed during inspection: {relative:?}"
                )));
            }
        }
        if version(&fstat(directory)?) != before {
            return Err(invalid(format!(
                "directory changed during inspection: {path:?}"
            )));
        }
        Ok(())
    }

    // Recheck each entry in case a writer still holds an open directory.
    fn remove_contents(&self, root: &ReleaseRoot) -> io::Result<()> {
        self.remove_directory(root, &root.handle, Path::new(""), &mut BTreeMap::new())
    }

    fn remove_directory(
        &self,
        root: &ReleaseRoot,
        directory: &File,
        path: &Path,
        links: &mut BTreeMap<(u64, u64), [u64; 9]>,
    ) -> io::Result<()> {
        for entry in Dir::read_from(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let name = OsStr::from_bytes(name.to_bytes());
            let relative = path.join(name);
            let changed = || changed_entry(&relative);
            let saved = self.entries.get(&relative).ok_or_else(changed)?;
            let stat = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let key = (saved.version[0], saved.version[1]);
            let expected = links.get(&key).unwrap_or(&saved.version);
            if version(&stat) != *expected {
                return Err(changed());
            }
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let child = open_entry(directory, name, OFlags::DIRECTORY)?;
                if version(&fstat(&child)?) != saved.version {
                    return Err(changed());
                }
                self.remove_directory(root, &child, &relative, links)?;
                let current = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
                if (current.st_dev, current.st_ino) != (stat.st_dev, stat.st_ino) {
                    return Err(changed());
                }
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            } else {
                // Pin the checked inode across rename, including the last link.
                let file = openat(
                    directory,
                    name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                if version(&fstat(&file)?) != *expected {
                    return Err(changed());
                }
                root.remove_file(directory, name, &relative, stat, saved)?;
                if stat.st_nlink > 1 {
                    // Our rename and unlink change ctime and nlink for all aliases.
                    let after = fstat(&file)?;
                    let mut updated = stat;
                    updated.st_nlink -= 1;
                    updated.st_ctime = after.st_ctime;
                    updated.st_ctime_nsec = after.st_ctime_nsec;
                    if version(&after) != version(&updated) {
                        return Err(changed());
                    }
                    links.insert(key, version(&after));
                }
                #[cfg(test)]
                release_hooks::after_unlink()?;
            }
        }
        directory.sync_all()
    }
}

fn changed_entry(relative: &Path) -> io::Error {
    invalid(format!(
        "Workspace changed during release. Review {relative:?} and the remaining files before retrying"
    ))
}

pub(super) fn inventory(handle: &File, spec: &BackgroundCodingRootSpec) -> io::Result<Inventory> {
    let mut inventory = Inventory::default();
    inventory.hash.update(b"codepursuit-release-v1\0");
    field(&mut inventory.hash, &serde_json::to_vec(spec)?);
    inventory.visit(handle, Path::new(""))?;
    Ok(inventory)
}

impl ReleaseRoot {
    fn verify_file_parent(&self, directory: &File, relative: &Path) -> io::Result<()> {
        let root_name = self.path.file_name().expect("release root has a name");
        let root = open_entry(&self.container, root_name, OFlags::DIRECTORY)?;
        if identity(&root)? != identity(&self.handle)? {
            return Err(invalid("workspace root was replaced"));
        }
        let parent = relative.parent().expect("file path has a name");
        if !parent.as_os_str().is_empty() {
            let current = open_entry(&root, parent.as_os_str(), OFlags::DIRECTORY)?;
            if identity(&current)? != identity(directory)? {
                return Err(invalid("parent directory was replaced"));
            }
        }
        Ok(())
    }

    fn remove_file(
        &self,
        directory: &File,
        name: &OsStr,
        relative: &Path,
        mut expected: Stat,
        saved: &Entry,
    ) -> io::Result<()> {
        let held = self.held_name();
        let held = OsStr::new(&held);
        #[cfg(test)]
        if let Some(edit) = release_hooks::BEFORE_FILE_REMOVE.take() {
            edit();
        }
        // A writer may still have the directory open. Only unlink from the
        // owner container, after checking the object that actually moved.
        renameat_with(
            directory,
            name,
            &self.container,
            held,
            RenameFlags::NOREPLACE,
        )?;
        #[cfg(test)]
        if let Some(edit) = release_hooks::AFTER_FILE_MOVE.take() {
            edit();
        }
        let mut remove = || -> io::Result<()> {
            let moved = statat(&self.container, held, AtFlags::SYMLINK_NOFOLLOW)?;
            // Rename changes ctime. Check the bytes too, since a same-size
            // write through another link could otherwise go undetected.
            expected.st_ctime = moved.st_ctime;
            expected.st_ctime_nsec = moved.st_ctime_nsec;
            if version(&moved) != version(&expected)
                || entry_digest(&self.container, held, &moved)? != saved.digest
            {
                return Err(changed_entry(relative));
            }
            // The source handle follows a directory that an editor moves out.
            // Check its original binding after taking the file out of that directory.
            self.verify_file_parent(directory, relative)
                .map_err(|error| {
                    invalid(format!(
                        "Could not verify the parent of {relative:?}: {error}"
                    ))
                })?;
            if version(&statat(&self.container, held, AtFlags::SYMLINK_NOFOLLOW)?)
                != version(&moved)
            {
                return Err(changed_entry(relative));
            }
            unlinkat(&self.container, held, AtFlags::empty())?;
            Ok(())
        };
        if let Err(error) = remove() {
            // Never overwrite a second save to the original name.
            let restore = renameat_with(
                &self.container,
                held,
                directory,
                name,
                RenameFlags::NOREPLACE,
            );
            // Use the handle's current path only for the recovery message.
            let destination =
                match fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd())) {
                    Ok(path) => format!("{:?}", path.join(name)),
                    Err(lookup) => {
                        format!("{name:?} in its original directory (path unavailable: {lookup})")
                    }
                };
            if let Err(restore) = restore {
                return Err(invalid(format!(
                    "{error}. Could not restore {destination}: {restore}. Move {:?} to a safe location before retrying",
                    self.path.with_file_name(held)
                )));
            }
            if let Err(sync) = directory
                .sync_all()
                .and_then(|()| self.container.sync_all())
            {
                return Err(invalid(format!(
                    "{error}. Restored {destination} but could not sync the directories: {sync}"
                )));
            }
            return Err(invalid(format!("{error}. Restored {destination}")));
        }
        Ok(())
    }

    fn inventory(&self, root: &BackgroundCodingRoot) -> io::Result<Inventory> {
        let inventory = inventory(&self.handle, &root.spec)?;
        self.verify(&root.spec)?;
        Ok(inventory)
    }

    fn preview(
        &self,
        root: &BackgroundCodingRoot,
        inventory: &Inventory,
        recovery_path: &Path,
        check: ReleaseCheck<'_>,
    ) -> io::Result<Option<ReleasePreview>> {
        let baseline = baseline::load(&self.container, &root.spec)?;
        let reason = if baseline.is_some() {
            "Entries changed since checkout"
        } else {
            "Initial inventory unavailable. Retaining these entries"
        };
        let mut initial = baseline.unwrap_or_default();
        let mut changes = Vec::new();
        for (path, entry) in &inventory.entries {
            if initial.remove(path) != Some(entry.digest) {
                changes.push(path.clone());
            }
        }
        // A parent already deleted from the journal cannot resume this tree.
        // The user may have moved a late edit out to unblock physical cleanup.
        if !self.deleting() && matches!(check, ReleaseCheck::Task(_)) {
            changes.extend(initial.into_keys());
        }
        if changes.is_empty() {
            return Ok(None);
        }
        changes.sort_by_key(|path| path.starts_with(".git"));
        let examples = changes
            .iter()
            .take(5)
            .map(|path| format!("{path:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        let path = recovery_path
            .to_str()
            .ok_or_else(|| invalid("invalid workspace path"))?;
        let quoted = shlex::try_quote(path).map_err(invalid)?;
        let summary = format!(
            "{reason} ({}): {examples}. Keep the workspace at {path} or copy it, including .git, to a separate empty directory you choose. Replace the example destination and verify the copy before discarding: cp -aT -- {quoted} /path/to/empty-backup",
            changes.len()
        );
        Ok(Some(ReleasePreview {
            summary: crate::terminal_text::single_line_terminal_text(&summary),
            token: format!("{:x}", inventory.hash.clone().finalize()),
        }))
    }
}

/// Inspect only on an explicit release or deletion request, while the owner locks are held.
pub(crate) fn release_preview(
    database: &Path,
    root: &BackgroundCodingRoot,
) -> io::Result<Option<ReleasePreview>> {
    match release_root(database, root)? {
        Some(target) => target.preview(
            root,
            &target.inventory(root)?,
            &target.path,
            ReleaseCheck::Task(None),
        ),
        None => Ok(None),
    }
}

/// Recheck after recording durable intent, even on retry. A pending release is not consent.
pub(crate) fn remove_checked(
    database: &Path,
    root: &BackgroundCodingRoot,
    expected: Option<&str>,
) -> io::Result<bool> {
    remove(database, root, ReleaseCheck::Task(expected))
}

/// Only after logical deletion. Every surviving entry still needs to match.
pub(super) fn remove_after_parent_delete(
    database: &Path,
    root: &BackgroundCodingRoot,
) -> io::Result<bool> {
    remove(database, root, ReleaseCheck::ParentCleanup)
}

fn remove(
    database: &Path,
    root: &BackgroundCodingRoot,
    check: ReleaseCheck<'_>,
) -> io::Result<bool> {
    let Some(mut target) = release_root(database, root)? else {
        return Ok(false);
    };
    let attempt = (|| -> io::Result<()> {
        // Move the whole tree before the authoritative scan. An editor saving
        // by the published pathname can no longer replace a checked file.
        target.detach(&root.spec)?;
        let inventory = target.inventory(root)?;
        if let ReleaseCheck::Task(Some(expected)) = check {
            let actual = inventory.hash.clone().finalize();
            if format!("{actual:x}") != expected {
                return Err(invalid(
                    "workspace changed after preview. Review it again before discarding",
                ));
            }
        } else if let Some(preview) =
            target.preview(root, &inventory, &target.recovery_path(), check)?
        {
            return Err(invalid(preview.summary));
        }
        target.start_deleting(&root.spec)?;
        inventory.remove_contents(&target)?;
        // An editor can recreate a path from an earlier failure while the
        // detached tree is being emptied. Keep both paths visible on conflict.
        if release_root(database, root)?.is_none() {
            return Err(invalid("coding workspace disappeared during release"));
        }
        target.finish(&root.spec)
    })();
    if let Err(error) = attempt {
        if let Err(restore) = target.restore(&root.spec) {
            return Err(invalid(format!(
                "{error}. Could not restore {:?}: {restore}",
                target.path
            )));
        }
        return Err(invalid(format!(
            "{error}. Check {:?} before retrying.",
            target.path
        )));
    }
    Ok(true)
}

#[cfg(test)]
#[path = "release_retry_tests.rs"]
mod retry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_hard_links_are_removed_together() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("parent.db");
        let (allocation, mut root) = super::super::tests::allocated(&database);
        let path = allocation.workspace.root_path();
        fs::write(path.join("first"), "shared").unwrap();
        fs::hard_link(path.join("first"), path.join("second")).unwrap();
        let preview = release_preview(&database, &root).unwrap().unwrap();
        root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
        assert!(remove_checked(&database, &root, Some(&preview.token)).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn pending_retry_keeps_new_files_in_an_unpublished_root() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("parent.db");
        let (allocation, mut root) = super::super::tests::allocated(&database);
        let path = allocation.workspace.root_path();
        let file = path.join("note");
        fs::write(&file, "before").unwrap();
        let preview = release_preview(&database, &root).unwrap().unwrap();
        assert!(preview.summary.contains(".preparing"));
        root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
        fs::write(&file, "after").unwrap();
        assert!(remove_checked(&database, &root, Some(&preview.token)).is_err());
        assert!(remove_coding_workspace(&database, &root).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"after");

        let before_write = release_preview(&database, &root).unwrap().unwrap();
        fs::write(path.join("late"), "late").unwrap();
        assert!(remove_checked(&database, &root, Some(&before_write.token)).is_err());
        assert_eq!(fs::read(path.join("late")).unwrap(), b"late");
        let fresh = release_preview(&database, &root).unwrap().unwrap();
        release_hooks::INTERRUPT_AFTER_UNLINK.set(true);
        let error = remove_checked(&database, &root, Some(&fresh.token)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("interrupted after the first unlink")
        );
        assert!(!restore_unstarted_release(&database, &root).unwrap());
        assert!(!path.exists());
        let remainder = release_preview(&database, &root).unwrap().unwrap();
        assert_ne!(fresh.token, remainder.token);
        assert!(remove_checked(&database, &root, Some(&fresh.token)).is_err());
        assert!(remove_checked(&database, &root, Some(&remainder.token)).unwrap());
        assert!(!remove_coding_workspace(&database, &root).unwrap());
    }
}
