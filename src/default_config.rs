use codepursuit::ProductConfig;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(super) struct WorkspacePaths {
    pub(super) config_path: PathBuf,
    pub(super) database_path: PathBuf,
}

pub(super) fn paths_for_workspace(workspace: &Path) -> io::Result<WorkspacePaths> {
    let key = workspace_key(workspace);
    let config_directory = config_home()?.join("codepursuit/workspaces").join(&key);
    let data_directory = data_home()?.join("codepursuit/workspaces").join(key);
    Ok(WorkspacePaths {
        config_path: config_directory.join("config.json"),
        database_path: data_directory.join("session.db"),
    })
}

pub(super) fn find_for_current_workspace() -> Result<(PathBuf, ProductConfig), String> {
    let (config_path, root) = nearest_config()?;
    let text = crate::read_config(&config_path).map_err(|error| {
        format!(
            "default config {} exists but could not be read: {error}",
            config_path.display()
        )
    })?;
    let config = crate::parse_product_config(&text).map_err(|error| {
        format!(
            "default config {} exists but is invalid: {error}",
            config_path.display()
        )
    })?;
    let configured_workspace = fs::canonicalize(config.workspace_root()).map_err(|error| {
        format!(
            "default config {} names Workspace {}, which cannot be resolved: {error}",
            config_path.display(),
            config.workspace_root().display()
        )
    })?;
    if configured_workspace != root {
        return Err(format!(
            "default config {} names Workspace {}, but lookup matched {}; fix or remove this nearest config",
            config_path.display(),
            configured_workspace.display(),
            root.display()
        ));
    }
    Ok((config_path, config))
}

/// Find the first candidate without opening a different project's configuration.
pub(super) fn nearest_config() -> Result<(PathBuf, PathBuf), String> {
    let cwd =
        env::current_dir().map_err(|error| format!("cannot read current directory: {error}"))?;
    let cwd = fs::canonicalize(&cwd)
        .map_err(|error| format!("cannot resolve current directory: {error}"))?;
    let config_home = config_home().map_err(|error| error.to_string())?;
    let mut workspace = Some(cwd.as_path());

    while let Some(root) = workspace {
        let config_path = config_home
            .join("codepursuit/workspaces")
            .join(workspace_key(root))
            .join("config.json");
        match fs::symlink_metadata(&config_path) {
            Ok(_) => return Ok((config_path, root.to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect default config {}: {error}",
                    config_path.display()
                ));
            }
        }
        workspace = root.parent();
    }

    Err(format!(
        "no CodePursuit config was found for {} or its parents; run `codepursuit init` in the project root",
        cwd.display()
    ))
}

pub(super) struct DiscoveredProject {
    pub(super) config_path: PathBuf,
    pub(super) workspace_root: PathBuf,
    pub(super) config: ProductConfig,
}

#[derive(serde::Serialize)]
pub(super) struct ProjectDiscoveryIssue {
    pub(super) config_path: PathBuf,
    pub(super) message: &'static str,
}

#[derive(Default)]
pub(super) struct ProjectDiscovery {
    pub(super) projects: Vec<DiscoveredProject>,
    pub(super) issues: Vec<ProjectDiscoveryIssue>,
}

pub(super) fn discover_projects() -> io::Result<ProjectDiscovery> {
    Ok(discover_projects_at(
        &config_home()?.join("codepursuit/workspaces"),
    ))
}

fn discover_projects_at(directory: &Path) -> ProjectDiscovery {
    let mut discovery = ProjectDiscovery::default();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return discovery,
        Err(_) => {
            discovery.issues.push(ProjectDiscoveryIssue {
                config_path: directory.to_path_buf(),
                message: "Workspace config directory could not be read",
            });
            return discovery;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                discovery.issues.push(ProjectDiscoveryIssue {
                    config_path: directory.to_path_buf(),
                    message: "Workspace config directory entry could not be read",
                });
                continue;
            }
        };
        let name = entry.file_name();
        let Some(key) = name.to_str().filter(|name| is_workspace_key(name)) else {
            continue;
        };
        let config_path = entry.path().join("config.json");
        let result = match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => discover_project(&config_path, key),
            Ok(_) => Err("Workspace config entry is not a directory"),
            Err(_) => Err("Workspace config entry could not be inspected"),
        };
        match result {
            Ok(project) => discovery.projects.push(project),
            Err(message) => discovery.issues.push(ProjectDiscoveryIssue {
                config_path,
                message,
            }),
        }
    }
    discovery.projects.sort_by(|left, right| {
        left.workspace_root
            .cmp(&right.workspace_root)
            .then_with(|| left.config_path.cmp(&right.config_path))
    });
    discovery
        .issues
        .sort_by(|left, right| left.config_path.cmp(&right.config_path));
    discovery
}

fn discover_project(config_path: &Path, key: &str) -> Result<DiscoveredProject, &'static str> {
    // Inspect the file before opening so FIFOs and device files cannot block discovery.
    let metadata = fs::metadata(config_path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            "Workspace config is missing"
        } else {
            "Workspace config could not be inspected"
        }
    })?;
    if !metadata.is_file() {
        return Err("Workspace config is not a regular file");
    }
    let config_path =
        fs::canonicalize(config_path).map_err(|_| "Workspace config could not be resolved")?;
    let text =
        crate::read_config(&config_path).map_err(|_| "Workspace config could not be read")?;
    let config = crate::parse_product_config(&text).map_err(|_| "Workspace config is invalid")?;
    if !config.workspace_root().is_absolute() || !config.database_path().is_absolute() {
        return Err("Workspace config requires absolute workspace_root and database_path");
    }
    let workspace_root = fs::canonicalize(config.workspace_root())
        .map_err(|_| "Configured Workspace root could not be resolved")?;
    if !workspace_root.is_dir() {
        return Err("Configured Workspace root is not a directory");
    }
    if workspace_key(&workspace_root) != key {
        return Err("Configured Workspace root does not match its config directory");
    }
    Ok(DiscoveredProject {
        config_path,
        workspace_root,
        config,
    })
}

fn is_workspace_key(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn data_directory_has_entries(directory: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_dir() {
        return Ok(true);
    }
    let mut entries = fs::read_dir(directory)?;
    match entries.next() {
        Some(entry) => {
            entry?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn config_home() -> io::Result<PathBuf> {
    base_directory("XDG_CONFIG_HOME", ".config")
}

fn data_home() -> io::Result<PathBuf> {
    base_directory("XDG_DATA_HOME", ".local/share")
}

fn base_directory(variable: &str, fallback: &str) -> io::Result<PathBuf> {
    if let Some(value) = env::var_os(variable) {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Ok(path);
        }
    }

    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("HOME is unavailable; set HOME or an absolute {variable}"),
            )
        })?;
    Ok(home.join(fallback))
}

fn workspace_key(workspace: &Path) -> String {
    format!("{:x}", Sha256::digest(workspace.as_os_str().as_bytes()))
}
