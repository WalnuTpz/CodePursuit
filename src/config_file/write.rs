use super::MAX_CONFIG_BYTES;
use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, open, openat, renameat_with, statat, unlinkat,
};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Version {
    metadata: Metadata,
    pub(super) bytes: Vec<u8>,
}

impl Version {
    pub(super) fn read(path: &Path) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match open(path, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::LOOP) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} is a symbolic link. Edit its target directly.",
                        path.display()
                    ),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        Self::from_file(&file)
    }

    fn from_file(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular config file",
            ));
        }
        let mut bytes = Vec::with_capacity(MAX_CONFIG_BYTES + 1);
        file.take((MAX_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok(Self { metadata, bytes })
    }

    fn check(&self, path: &Path, directory: &File, name: &OsStr) -> io::Result<()> {
        let current = Self::read(path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::InvalidInput => conflict(path),
            _ => error,
        })?;
        if current.bytes != self.bytes
            || current.metadata.permissions() != self.metadata.permissions()
            || !same_file(&current.metadata, &self.metadata)
            || !names_file(directory, name, &self.metadata)?
        {
            return Err(conflict(path));
        }
        Ok(())
    }
}

// A file descriptor can still be readable after its name has been replaced.
fn names_file(directory: &File, name: &OsStr, metadata: &Metadata) -> io::Result<bool> {
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(entry) => Ok(entry.st_dev == metadata.dev() && entry.st_ino == metadata.ino()),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn conflict(path: &Path) -> io::Error {
    io::Error::other(format!(
        "config version conflict at {}. Nothing was written. Review the current file before retrying.",
        path.display()
    ))
}

pub(super) fn publish(path: &Path, expected: Option<&Version>, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(1);
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "expected a config file name")
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = File::open(parent)?;
    let temporary = format!(
        ".codepursuit-{}-{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    );
    let temporary = OsStr::new(&temporary);
    let mut file = File::from(openat(
        &directory,
        temporary,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let result = (|| -> io::Result<()> {
        let permissions = match expected {
            Some(original) => original.metadata.permissions(),
            None => file.metadata()?.permissions(),
        };
        file.write_all(bytes)?;
        if expected.is_some() {
            file.set_permissions(permissions.clone())?;
        }
        file.sync_all()?;

        // Rename replaces the file inode. CodePursuit writers coordinate on
        // the directory. Other editors can still race the final checks.
        directory.lock()?;
        file.rewind()?;
        let staged = Version::from_file(&file)?;
        if staged.bytes != bytes
            || staged.metadata.permissions() != permissions
            || !names_file(&directory, temporary, &staged.metadata)?
            || !same_file(&directory.metadata()?, &fs::metadata(parent)?)
        {
            return Err(conflict(path));
        }
        let flags = match expected {
            Some(original) => {
                original.check(path, &directory, name)?;
                RenameFlags::empty()
            }
            None => RenameFlags::NOREPLACE,
        };
        renameat_with(&directory, temporary, &directory, name, flags)?;
        Ok(())
    })();
    if let Err(error) = result {
        if let Ok(metadata) = file.metadata()
            && matches!(names_file(&directory, temporary, &metadata), Ok(true))
        {
            let _ = unlinkat(&directory, temporary, AtFlags::empty());
        }
        return Err(error);
    }
    directory
        .sync_all()
        .map_err(|source| sync_failed(path, bytes, source))
}

#[derive(Debug)]
struct PublicationOutcomeUnknown {
    path: PathBuf,
    source: io::Error,
    visible: io::Result<bool>,
}

fn sync_failed(path: &Path, expected: &[u8], source: io::Error) -> io::Error {
    io::Error::other(PublicationOutcomeUnknown {
        path: path.to_owned(),
        source,
        visible: Version::read(path).map(|current| current.bytes == expected),
    })
}

impl fmt::Display for PublicationOutcomeUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Published {} but parent directory sync failed ({}). ",
            self.path.display(),
            self.source
        )?;
        match &self.visible {
            Ok(true) => f.write_str("The new contents are visible. ")?,
            Ok(false) => f.write_str("The current file differs from the published contents. ")?,
            Err(error) => write!(f, "Could not read back the file ({error}). ")?,
        }
        f.write_str("Durability is unknown. Inspect the file before retrying.")
    }
}

impl std::error::Error for PublicationOutcomeUnknown {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_sync_error_reports_readback_without_republishing_or_exposing_contents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.json");
        let failed = || {
            let error = sync_failed(&path, b"saved", io::Error::other("directory I/O error"));
            let message = error.to_string();
            assert!(message.contains("directory I/O error"));
            assert!(message.contains("Durability is unknown"));
            message
        };
        fs::write(&path, b"saved").unwrap();
        assert!(failed().contains("new contents are visible"));
        fs::write(&path, b"private edit").unwrap();
        let message = failed();
        assert!(message.contains("differs"));
        assert!(!message.contains("private edit"));
        assert_eq!(fs::read(&path).unwrap(), b"private edit");
        fs::remove_file(&path).unwrap();
        assert!(failed().contains("Could not read back"));
        assert!(!path.exists());
    }
}
