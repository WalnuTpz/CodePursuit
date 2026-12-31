mod children;
mod rebind;
pub use rebind::RestoreProject;
pub(crate) use rebind::check_ancestors;

use crate::config_file::{ConfigFileError, show_config};
use crate::data_directory::sibling_cas_root;
use crate::product::{ProductConfig, ProductError};
use crate::session::{SessionRuntimeError, acquire_owner_lock};
use codepursuit_storage::SqliteJournalError;
use rustix::fs::{CWD, OFlags, RenameFlags, renameat_with};
use serde::Serialize;
use serde_json::Value;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataBackupReport {
    pub output: PathBuf,
    pub config_path: PathBuf,
    pub databases: usize,
    pub sessions: usize,
    pub blobs: usize,
    pub pending_mutations: usize,
}

#[derive(Debug)]
pub enum DataBackupError {
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    PublishedDurabilityUnknown {
        output: PathBuf,
        parent: PathBuf,
        source: io::Error,
    },
    Config(ConfigFileError),
    ProductConfig(ProductError),
    Storage(SqliteJournalError),
    ChildOwnership(String),
    Owner(SessionRuntimeError),
    DestinationExists(PathBuf),
    DestinationInsideWorkspace(PathBuf),
    SourceOutputOverlap {
        source: PathBuf,
        output: PathBuf,
    },
    UnsafeDataEntry(PathBuf),
    InvalidDataLayout(&'static str),
    NonUtf8Path(PathBuf),
}

impl fmt::Display for DataBackupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "could not {action} {}: {source}", path.display()),
            Self::PublishedDurabilityUnknown {
                output,
                parent,
                source,
            } => write!(
                formatter,
                "output directory {} was published, but durability is not confirmed: could not open or sync parent {}: {source}; retain and inspect the output before retrying or removing it",
                output.display(),
                parent.display()
            ),
            Self::Config(error) => write!(formatter, "could not read configuration: {error}"),
            Self::ProductConfig(error) => write!(formatter, "invalid configuration: {error}"),
            Self::Storage(error) => write!(formatter, "database backup failed: {error}"),
            Self::Owner(error) => write!(formatter, "database owner lock failed: {error}"),
            Self::DestinationExists(path) => {
                write!(formatter, "destination already exists: {}", path.display())
            }
            Self::DestinationInsideWorkspace(path) => write!(
                formatter,
                "destination must be outside the configured Workspace: {}",
                path.display()
            ),
            Self::SourceOutputOverlap { source, output } => write!(
                formatter,
                "source and destination overlap: {} and {}",
                source.display(),
                output.display()
            ),
            Self::UnsafeDataEntry(path) => write!(
                formatter,
                "backup data contains a symlink or special file: {}",
                path.display()
            ),
            Self::InvalidDataLayout(detail) => formatter.write_str(detail),
            Self::ChildOwnership(detail) => formatter.write_str(detail),
            Self::NonUtf8Path(path) => write!(
                formatter,
                "configuration and output paths must be UTF-8: {}",
                path.display()
            ),
        }
    }
}

impl Error for DataBackupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::PublishedDurabilityUnknown { source, .. } => {
                Some(source)
            }
            Self::Config(error) => Some(error),
            Self::ProductConfig(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Owner(error) => Some(error),
            Self::DestinationExists(_)
            | Self::DestinationInsideWorkspace(_)
            | Self::SourceOutputOverlap { .. }
            | Self::UnsafeDataEntry(_)
            | Self::ChildOwnership(_)
            | Self::InvalidDataLayout(_)
            | Self::NonUtf8Path(_) => None,
        }
    }
}

pub fn backup_data(config_path: &Path, output: &Path) -> Result<DataBackupReport, DataBackupError> {
    let cwd = current_dir()?;
    let config_path = absolute_path(config_path, &cwd);
    let output = absolute_path(output, &cwd);
    let (mut document, config) = read_config(&config_path)?;
    let database = absolute_path(config.database_path(), &cwd);
    let workspace = absolute_path(config.workspace_root(), &cwd);
    set_config_path(&mut document, "database_path", &database)?;
    set_config_path(&mut document, "workspace_root", &workspace)?;

    validate_target(&output)?;
    reject_destination_inside_workspaces(
        &output,
        std::iter::once(workspace.as_path())
            .chain(config.linked_workspace().map(|(_, linked)| linked))
            .chain(config.reference_directory_paths()),
        false,
    )?;
    for source in std::iter::once(config_path.clone()).chain(data_paths(&database)) {
        reject_overlap(&source, &output)?;
    }

    require_regular_file(&database)?;
    let main_lock = acquire_owner_lock(&database).map_err(DataBackupError::Owner)?;
    let stage = create_stage(&output)?;
    let data = stage.path.join("data");
    create_private_dir(&data).map_err(|source| io_error("create data directory", &data, source))?;

    let database_name = database
        .file_name()
        .ok_or(DataBackupError::InvalidDataLayout(
            "configured database path has no file name",
        ))?;
    let staged_database = data.join(database_name);
    rebind::backup_main(&database, &staged_database, &config)?;
    make_private_file(&staged_database)?;

    let source_cas = sibling_cas_root(&database);
    let staged_cas = sibling_cas_root(&staged_database);
    if path_exists_nofollow(&source_cas)? {
        copy_tree(&source_cas, &staged_cas)?;
    }

    let mut totals = Totals::default();
    totals.add_database(
        codepursuit_storage::validate_database_backup(&staged_database, &staged_cas)
            .map_err(DataBackupError::Storage)?,
    );
    let _child_locks = children::copy(&database, &staged_database, true, &mut totals)?;

    let backup_config = render_config(&document);
    write_private_file(
        &stage.path.join("source-config.json"),
        backup_config.as_bytes(),
    )?;
    sync_directory(&data)?;
    sync_directory(&stage.path)?;
    publish_stage(stage, &output)?;

    drop(main_lock);
    Ok(totals.report(output.clone(), output.join("source-config.json")))
}

pub fn restore_data(input: &Path, output: &Path) -> Result<DataBackupReport, DataBackupError> {
    restore(input, output, None)
}

pub fn restore_project_copy(
    input: &Path,
    output: &Path,
    project: &RestoreProject,
) -> Result<DataBackupReport, DataBackupError> {
    restore(input, output, Some(project))
}

fn restore(
    input: &Path,
    output: &Path,
    project: Option<&RestoreProject>,
) -> Result<DataBackupReport, DataBackupError> {
    let cwd = current_dir()?;
    let input = absolute_path(input, &cwd);
    let output = absolute_path(output, &cwd);
    require_directory(&input)?;
    let source_config_path = input.join("source-config.json");
    require_regular_file(&source_config_path)?;
    let (mut document, config) = read_config(&source_config_path)?;
    let source_database = absolute_path(config.database_path(), &cwd);
    let workspace = absolute_path(config.workspace_root(), &cwd);
    let database_name = source_database
        .file_name()
        .ok_or(DataBackupError::InvalidDataLayout(
            "backup configuration database path has no file name",
        ))?;

    validate_target(&output)?;
    reject_destination_inside_workspaces(
        &output,
        std::iter::once(workspace.as_path())
            .chain(config.linked_workspace().map(|(_, linked)| linked))
            .chain(config.reference_directory_paths()),
        true,
    )?;
    reject_overlap(&input, &output)?;
    for path in data_paths(&source_database) {
        reject_saved_overlap(&path, &output)?;
    }

    let source_data = input.join("data");
    if let Some(project) = project {
        project.prepare(&input, &output, &config, &mut document)?;
    } else {
        set_config_path(&mut document, "workspace_root", &workspace)?;
    }
    require_directory(&source_data)?;
    let source_database_image = source_data.join(database_name);
    require_regular_file(&source_database_image)?;
    rebind::check_locations(&source_database_image, &output, project)?;
    let source_cas = sibling_cas_root(&source_database_image);
    if path_exists_nofollow(&source_cas)? {
        require_directory(&source_cas)?;
    }
    let stage = create_stage(&output)?;
    let staged_data = stage.path.join("data");
    create_private_dir(&staged_data)
        .map_err(|source| io_error("create data directory", &staged_data, source))?;
    let staged_database = staged_data.join(database_name);
    copy_regular_file(&source_database_image, &staged_database)?;
    if path_exists_nofollow(&source_cas)? {
        copy_tree(&source_cas, &sibling_cas_root(&staged_database))?;
    }
    let final_database = output.join("data").join(database_name);
    let final_database = absolute_path(&final_database, &cwd);
    set_config_path(&mut document, "database_path", &final_database)?;
    if let Some(project) = project {
        project.fork(&config, &document, &staged_database)?;
        make_private_file(&staged_database)?;
    }

    let mut totals = Totals::default();
    let staged_cas = sibling_cas_root(&staged_database);
    totals.add_database(
        codepursuit_storage::validate_database_backup(&staged_database, &staged_cas)
            .map_err(DataBackupError::Storage)?,
    );
    children::copy(&source_database_image, &staged_database, false, &mut totals)?;
    sync_directory(&staged_data)?;

    let restore_config = render_config(&document);
    write_private_file(&stage.path.join("config.json"), restore_config.as_bytes())?;
    sync_directory(&stage.path)?;
    publish_stage(stage, &output)?;

    Ok(totals.report(output.clone(), output.join("config.json")))
}

#[derive(Default)]
struct Totals {
    databases: usize,
    sessions: usize,
    blobs: usize,
    pending_mutations: usize,
}

impl Totals {
    fn add_database(&mut self, summary: codepursuit_storage::DatabaseBackupSummary) {
        self.databases += 1;
        self.sessions += summary.sessions;
        self.blobs += summary.blobs;
        self.pending_mutations += summary.pending_mutations;
    }

    fn report(self, output: PathBuf, config_path: PathBuf) -> DataBackupReport {
        DataBackupReport {
            output,
            config_path,
            databases: self.databases,
            sessions: self.sessions,
            blobs: self.blobs,
            pending_mutations: self.pending_mutations,
        }
    }
}

struct StageDirectory {
    path: PathBuf,
    published: bool,
}

impl Drop for StageDirectory {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn read_config(path: &Path) -> Result<(Value, ProductConfig), DataBackupError> {
    let shown = show_config(path).map_err(DataBackupError::Config)?;
    let document = serde_json::from_str(&shown).expect("show_config returns validated JSON");
    let config = ProductConfig::from_json(&shown).map_err(DataBackupError::ProductConfig)?;
    Ok((document, config))
}

fn set_config_path(
    document: &mut Value,
    key: &'static str,
    path: &Path,
) -> Result<(), DataBackupError> {
    let value = path
        .to_str()
        .ok_or_else(|| DataBackupError::NonUtf8Path(path.to_path_buf()))?;
    document[key] = Value::String(value.to_owned());
    Ok(())
}

fn render_config(document: &Value) -> String {
    let mut text = serde_json::to_string_pretty(document)
        .expect("configuration JSON values serialize to JSON");
    text.push('\n');
    text
}

fn absolute_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn current_dir() -> Result<PathBuf, DataBackupError> {
    std::env::current_dir().map_err(|source| DataBackupError::Io {
        action: "resolve the current working directory",
        path: PathBuf::from("."),
        source,
    })
}

pub(crate) fn data_paths(database: &Path) -> [PathBuf; 8] {
    [
        database.to_path_buf(),
        sibling_cas_root(database),
        crate::child_data::root(database, codepursuit_storage::DeleteChildKind::Research),
        crate::child_data::root(database, codepursuit_storage::DeleteChildKind::Coding),
        database.with_extension("research"),
        database.with_extension("coding"),
        database.with_added_extension("coding-roots"),
        database.with_extension("coding-workspaces"),
    ]
}

fn validate_target(output: &Path) -> Result<(), DataBackupError> {
    if output.to_str().is_none() {
        return Err(DataBackupError::NonUtf8Path(output.to_path_buf()));
    }
    match fs::symlink_metadata(output) {
        Ok(_) => Err(DataBackupError::DestinationExists(output.to_path_buf())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error("inspect destination", output, source)),
    }
}

fn reject_destination_inside_workspaces<'a>(
    output: &Path,
    workspaces: impl IntoIterator<Item = &'a Path>,
    archived: bool,
) -> Result<(), DataBackupError> {
    let output_check = comparable_path(output, false)?;
    for workspace in workspaces {
        let workspace_check = comparable_path(workspace, archived)?;
        if output_check.starts_with(&workspace_check) {
            return Err(DataBackupError::DestinationInsideWorkspace(
                output.to_path_buf(),
            ));
        }
    }
    Ok(())
}

fn reject_overlap(source: &Path, output: &Path) -> Result<(), DataBackupError> {
    check_overlap(source, output, false)
}

pub(crate) fn reject_saved_overlap(source: &Path, output: &Path) -> Result<(), DataBackupError> {
    check_overlap(source, output, true)
}

fn check_overlap(source: &Path, output: &Path, archived: bool) -> Result<(), DataBackupError> {
    let source_check = comparable_path(source, archived)?;
    let output_check = comparable_path(output, false)?;
    if source_check.starts_with(&output_check) || output_check.starts_with(&source_check) {
        return Err(DataBackupError::SourceOutputOverlap {
            source: source.to_path_buf(),
            output: output.to_path_buf(),
        });
    }
    Ok(())
}

fn comparable_path(path: &Path, archived: bool) -> Result<PathBuf, DataBackupError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        current_dir()?.join(path)
    };
    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        match fs::symlink_metadata(existing) {
            Ok(_) => break,
            // Only saved locations may now be inaccessible. Compare the
            // suffix from the last reachable ancestor, as for an offline disk.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || (archived && error.kind() == io::ErrorKind::PermissionDenied) =>
            {
                let name = existing
                    .file_name()
                    .ok_or(DataBackupError::InvalidDataLayout(
                        "could not resolve a path component",
                    ))?;
                suffix.push(name.to_os_string());
                existing = existing.parent().ok_or(DataBackupError::InvalidDataLayout(
                    "could not resolve a path parent",
                ))?;
            }
            Err(source) => return Err(io_error("resolve path", &absolute, source)),
        }
    }
    let mut comparable =
        fs::canonicalize(existing).map_err(|source| io_error("resolve path", existing, source))?;
    for component in suffix.iter().rev() {
        comparable.push(component);
    }
    Ok(lexical_normalize(&comparable))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn create_stage(output: &Path) -> Result<StageDirectory, DataBackupError> {
    crate::data_directory::create_parent(output)
        .map_err(|source| io_error("create destination parent", output, source))?;
    let parent = parent_or_current(output);
    let name = output
        .file_name()
        .ok_or(DataBackupError::InvalidDataLayout(
            "destination path must name a new directory",
        ))?;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut temporary_name = OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(format!(
        ".codepursuit-{}-{timestamp:x}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let path = parent.join(temporary_name);
    create_private_dir(&path)
        .map_err(|source| io_error("create staging directory", &path, source))?;
    Ok(StageDirectory {
        path,
        published: false,
    })
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700).create(path)?;
    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
        let _ = fs::remove_dir(path);
        return Err(error);
    }
    Ok(())
}

fn publish_stage(mut stage: StageDirectory, output: &Path) -> Result<(), DataBackupError> {
    let parent = parent_or_current(output);
    let source_name = stage.path.file_name().expect("stage has a file name");
    let target_name = output
        .file_name()
        .ok_or(DataBackupError::InvalidDataLayout(
            "destination path must name a new directory",
        ))?;
    renameat_with(
        CWD,
        parent.join(source_name),
        CWD,
        parent.join(target_name),
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| io_error("publish backup directory", output, io::Error::from(error)))?;
    stage.published = true;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| DataBackupError::PublishedDurabilityUnknown {
            output: output.to_path_buf(),
            parent: parent.to_path_buf(),
            source,
        })
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), DataBackupError> {
    require_directory(source)?;
    create_private_dir(destination).map_err(|source_error| {
        io_error("create private data directory", destination, source_error)
    })?;
    for entry in read_entries(source)? {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|source_error| io_error("inspect data entry", &path, source_error))?;
        reject_unsafe_type(
            &path,
            file_type.is_symlink(),
            file_type.is_file(),
            file_type.is_dir(),
        )?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            copy_regular_file(&path, &target)?;
        }
    }
    sync_directory(destination)
}

fn sync_directory_if_present(path: &Path) -> Result<(), DataBackupError> {
    if path_exists_nofollow(path)? {
        sync_directory(path)?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<(), DataBackupError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| io_error("sync private directory", path, source))
}

fn copy_regular_file(source: &Path, destination: &Path) -> Result<(), DataBackupError> {
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(source)
        .map_err(|source_error| io_error("open data file", source, source_error))?;
    if !input
        .metadata()
        .map_err(|source_error| io_error("inspect data file", source, source_error))?
        .is_file()
    {
        return Err(DataBackupError::UnsafeDataEntry(source.to_path_buf()));
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
        .map_err(|source_error| io_error("create private data file", destination, source_error))?;
    io::copy(&mut input, &mut output)
        .map_err(|source_error| io_error("copy data file", destination, source_error))?;
    output
        .sync_all()
        .map_err(|source_error| io_error("sync data file", destination, source_error))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), DataBackupError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|source| io_error("create private file", path, source))?;
    file.write_all(bytes)
        .map_err(|source| io_error("write private file", path, source))?;
    file.sync_all()
        .map_err(|source| io_error("sync private file", path, source))
}

fn make_private_file(path: &Path) -> Result<(), DataBackupError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|source| io_error("set private file permissions", path, source))?;
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|source| io_error("sync database image", path, source))
}

fn read_entries(directory: &Path) -> Result<Vec<fs::DirEntry>, DataBackupError> {
    let mut entries = fs::read_dir(directory)
        .map_err(|source| io_error("read data directory", directory, source))?
        .map(|entry| {
            entry.map_err(|source| io_error("read data directory entry", directory, source))
        })
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn reject_unsafe_type(
    path: &Path,
    symlink: bool,
    regular_file: bool,
    directory: bool,
) -> Result<(), DataBackupError> {
    if symlink || (!regular_file && !directory) {
        return Err(DataBackupError::UnsafeDataEntry(path.to_path_buf()));
    }
    Ok(())
}

fn require_regular_file(path: &Path) -> Result<(), DataBackupError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| io_error("inspect database file", path, source))?;
    if !metadata.file_type().is_file() {
        return Err(DataBackupError::UnsafeDataEntry(path.to_path_buf()));
    }
    Ok(())
}

fn require_directory(path: &Path) -> Result<(), DataBackupError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| io_error("inspect data directory", path, source))?;
    if !metadata.file_type().is_dir() {
        return Err(DataBackupError::UnsafeDataEntry(path.to_path_buf()));
    }
    Ok(())
}

fn path_exists_nofollow(path: &Path) -> Result<bool, DataBackupError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect data path", path, source)),
    }
}

fn is_runtime_file(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        name.ends_with(".owner.lock")
            || name.ends_with("-wal")
            || name.ends_with("-shm")
            || name.ends_with("-journal")
    })
}

fn parent_or_current(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> DataBackupError {
    DataBackupError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}
