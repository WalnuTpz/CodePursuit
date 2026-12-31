use std::ffi::OsStr;
use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

pub(crate) fn create_parent(path: &Path) -> io::Result<()> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };

    let mut missing = Vec::new();
    let mut ancestor = parent.to_path_buf();
    while !ancestor.exists() {
        missing.push(ancestor.clone());
        let Some(next) = ancestor
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        else {
            ancestor = PathBuf::from(".");
            break;
        };
        ancestor = next.to_path_buf();
    }

    if missing.is_empty() {
        return Ok(());
    }

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    for directory in missing {
        File::open(directory)?.sync_all()?;
    }
    File::open(ancestor)?.sync_all()
}

pub(crate) fn sibling_cas_root(database: &Path) -> PathBuf {
    let mut name = database
        .file_name()
        .unwrap_or_else(|| OsStr::new("runtime.db"))
        .to_os_string();
    name.push(".cas");
    database.with_file_name(name)
}
