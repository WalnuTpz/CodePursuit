use crate::data_directory::sibling_cas_root;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat};
use serde::Serialize;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataUsageEntry {
    pub kind: &'static str,
    pub path: PathBuf,
    pub files: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataUsageReport {
    pub database_path: PathBuf,
    pub entries: Vec<DataUsageEntry>,
    pub total_files: usize,
    pub total_bytes: u64,
}

#[derive(Debug)]
pub enum DataUsageError {
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    UnsafeEntry(PathBuf),
    CounterOverflow,
}

impl fmt::Display for DataUsageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "could not {action} {}: {source}", path.display()),
            Self::UnsafeEntry(path) => write!(
                formatter,
                "data usage encountered a symlink or special file: {}",
                path.display()
            ),
            Self::CounterOverflow => formatter.write_str("data usage totals exceed report limits"),
        }
    }
}

impl Error for DataUsageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::UnsafeEntry(_) | Self::CounterOverflow => None,
        }
    }
}

#[derive(Default)]
struct FileUsage {
    files: usize,
    bytes: u64,
}

impl FileUsage {
    fn add_file(&mut self, bytes: u64) -> Result<(), DataUsageError> {
        self.files = self
            .files
            .checked_add(1)
            .ok_or(DataUsageError::CounterOverflow)?;
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or(DataUsageError::CounterOverflow)?;
        Ok(())
    }

    fn add_usage(&mut self, other: &Self) -> Result<(), DataUsageError> {
        self.files = self
            .files
            .checked_add(other.files)
            .ok_or(DataUsageError::CounterOverflow)?;
        self.bytes = self
            .bytes
            .checked_add(other.bytes)
            .ok_or(DataUsageError::CounterOverflow)?;
        Ok(())
    }
}

pub fn data_usage(database: &Path) -> Result<DataUsageReport, DataUsageError> {
    let cwd = std::env::current_dir().map_err(|source| DataUsageError::Io {
        action: "resolve the current directory for",
        path: PathBuf::from("."),
        source,
    })?;
    let database = if database.is_absolute() {
        database.to_path_buf()
    } else {
        cwd.join(database)
    };

    let categories = [
        ("database", database.clone(), false),
        ("cas", sibling_cas_root(&database), true),
        (
            "research",
            crate::child_data::root(&database, codepursuit_storage::DeleteChildKind::Research),
            true,
        ),
        (
            "coding",
            crate::child_data::root(&database, codepursuit_storage::DeleteChildKind::Coding),
            true,
        ),
        ("wal", companion_path(&database, "-wal"), false),
        ("shm", companion_path(&database, "-shm"), false),
        ("journal", companion_path(&database, "-journal"), false),
        (
            "owner_lock",
            companion_path(&database, ".owner.lock"),
            false,
        ),
    ];

    let mut entries = Vec::with_capacity(categories.len() + 1);
    let mut total = FileUsage::default();
    for (kind, path, is_tree) in categories {
        let usage = if is_tree {
            measure_tree(&path)?
        } else {
            measure_file(&path)?
        };
        total.add_usage(&usage)?;
        entries.push(DataUsageEntry {
            kind,
            path,
            files: usage.files,
            bytes: usage.bytes,
        });
    }

    let path = database.with_added_extension("coding-roots");
    let usage = measure_coding_roots(&path)?;
    total.add_usage(&usage)?;
    entries.push(DataUsageEntry {
        kind: "coding_roots",
        path,
        files: usage.files,
        bytes: usage.bytes,
    });

    Ok(DataUsageReport {
        database_path: database,
        entries,
        total_files: total.files,
        total_bytes: total.bytes,
    })
}

fn companion_path(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("runtime.db"))
        .to_os_string();
    name.push(suffix);
    database.with_file_name(name)
}

fn measure_file(path: &Path) -> Result<FileUsage, DataUsageError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(FileUsage::default()),
        Err(source) => {
            return Err(io_error("inspect data file", path, source));
        }
    };
    if !metadata.file_type().is_file() {
        return Err(DataUsageError::UnsafeEntry(path.to_path_buf()));
    }

    let mut usage = FileUsage::default();
    usage.add_file(metadata.len())?;
    Ok(usage)
}

fn measure_tree(path: &Path) -> Result<FileUsage, DataUsageError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(FileUsage::default()),
        Err(source) => return Err(io_error("inspect data directory", path, source)),
    };
    if !metadata.file_type().is_dir() {
        return Err(DataUsageError::UnsafeEntry(path.to_path_buf()));
    }
    measure_directory(path)
}

fn measure_directory(path: &Path) -> Result<FileUsage, DataUsageError> {
    let directory =
        fs::read_dir(path).map_err(|source| io_error("read data directory", path, source))?;
    let mut usage = FileUsage::default();
    for entry in directory {
        let entry = entry.map_err(|source| io_error("read data directory entry", path, source))?;
        let entry_path = entry.path();
        let metadata = fs::symlink_metadata(&entry_path)
            .map_err(|source| io_error("inspect data entry", &entry_path, source))?;
        let file_type = metadata.file_type();
        if file_type.is_file() {
            usage.add_file(metadata.len())?;
        } else if file_type.is_dir() {
            usage.add_usage(&measure_directory(&entry_path)?)?;
        } else {
            return Err(DataUsageError::UnsafeEntry(entry_path));
        }
    }
    Ok(usage)
}

fn measure_coding_roots(path: &Path) -> Result<FileUsage, DataUsageError> {
    let directory: File = match open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(directory) => directory.into(),
        Err(rustix::io::Errno::NOENT) => return Ok(FileUsage::default()),
        Err(source) => {
            return Err(io_error(
                "open coding workspace directory",
                path,
                source.into(),
            ));
        }
    };
    measure_coding_directory(&directory, path)
}

fn measure_coding_directory(directory: &File, path: &Path) -> Result<FileUsage, DataUsageError> {
    let entries = Dir::read_from(directory)
        .map_err(|source| io_error("read coding workspace directory", path, source.into()))?;
    let mut usage = FileUsage::default();
    for entry in entries {
        let entry =
            entry.map_err(|source| io_error("read coding workspace entry", path, source.into()))?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let entry_path = path.join(OsStr::from_bytes(name.to_bytes()));
        let stat = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|source| {
            io_error("inspect coding workspace entry", &entry_path, source.into())
        })?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let child: File = openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|source| {
                io_error(
                    "open coding workspace directory",
                    &entry_path,
                    source.into(),
                )
            })?
            .into();
            usage.add_usage(&measure_coding_directory(&child, &entry_path)?)?;
        } else {
            let size = u64::try_from(stat.st_size).map_err(|_| {
                io_error(
                    "measure coding workspace entry",
                    &entry_path,
                    io::Error::new(io::ErrorKind::InvalidData, "negative entry size"),
                )
            })?;
            usage.add_file(size)?;
        }
    }
    Ok(usage)
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> DataUsageError {
    DataUsageError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}
