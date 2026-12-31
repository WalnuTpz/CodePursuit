//! Preview and install one explicitly selected command or Skill directory.

use crate::ProductConfig;
use crate::data_directory::create_parent;
use crate::product::LoadedConfigField;
use codepursuit_core::WorkspaceRelativePathV1;
use codepursuit_extensions::{
    PERSONAL_SKILLS_DIRECTORY, SKILL_INSTRUCTION_MAX_BYTES, SKILLS_DIRECTORY,
    convert_opencode_command, valid_skill_name, validate_skill_directory_import,
};
use rustix::fs::{Mode, OFlags, RenameFlags, open, renameat_with};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_IMPORT_ENTRIES: usize = 1024;
const MAX_IMPORT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillImportFormat {
    OpencodeCommand,
    SkillDirectory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillImportTarget {
    Personal,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillImportRequest {
    pub format: SkillImportFormat,
    pub source: PathBuf,
    pub name: String,
    pub target: SkillImportTarget,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillImportFilePreview {
    pub path: String,
    pub kind: String,
    pub bytes: u64,
    pub executable: bool,
    pub text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillImportPreview {
    pub source_path: PathBuf,
    pub target_path: PathBuf,
    pub name: String,
    pub changes: Vec<String>,
    pub blockers: Vec<String>,
    pub files: Vec<SkillImportFilePreview>,
    pub skill_text: Option<String>,
    pub preview_id: Option<String>,
    pub applied: bool,
}

/// Reads and converts the selected source without creating any files or directories.
pub fn preview_skill_import(
    config: &ProductConfig,
    request: &SkillImportRequest,
) -> Result<SkillImportPreview, String> {
    preview_with_personal_root(
        config,
        request,
        config.personal_instruction_root().as_deref(),
    )
}

/// Repeats the preview and publishes only the candidate identified by `preview_id`.
pub fn apply_skill_import(
    config: &ProductConfig,
    request: &SkillImportRequest,
    preview_id: &str,
) -> Result<SkillImportPreview, String> {
    apply_with_personal_root(
        config,
        request,
        preview_id,
        config.personal_instruction_root().as_deref(),
    )
}

fn apply_with_personal_root(
    config: &ProductConfig,
    request: &SkillImportRequest,
    preview_id: &str,
    personal_root: Option<&Path>,
) -> Result<SkillImportPreview, String> {
    let PreparedImport {
        mut preview,
        entries,
    } = prepare_import(config, request, personal_root).map_err(|error| {
        format!("could not repeat the import preview; make a new preview: {error}")
    })?;
    if !preview.blockers.is_empty() {
        return Err(format!(
            "Skill import is blocked; make a new preview: {}",
            preview.blockers.join("; ")
        ));
    }
    if preview.preview_id.as_deref() != Some(preview_id) {
        return Err(
            "source, options, destination, or policy changed; make a new preview".to_owned(),
        );
    }
    publish_skill(&preview.target_path, &entries)?;
    preview.applied = true;
    Ok(preview)
}

fn preview_with_personal_root(
    config: &ProductConfig,
    request: &SkillImportRequest,
    personal_root: Option<&Path>,
) -> Result<SkillImportPreview, String> {
    Ok(prepare_import(config, request, personal_root)?.preview)
}

struct PreparedImport {
    preview: SkillImportPreview,
    entries: Vec<ImportEntry>,
}

struct ImportEntry {
    path: String,
    content: ImportContent,
}

enum ImportContent {
    Directory,
    File { bytes: Vec<u8>, executable: bool },
}

impl ImportEntry {
    fn preview(&self) -> SkillImportFilePreview {
        match &self.content {
            ImportContent::Directory => SkillImportFilePreview {
                path: self.path.clone(),
                kind: "directory".to_owned(),
                bytes: 0,
                executable: false,
                text: false,
            },
            ImportContent::File { bytes, executable } => SkillImportFilePreview {
                path: self.path.clone(),
                kind: "file".to_owned(),
                bytes: bytes.len() as u64,
                executable: *executable,
                text: std::str::from_utf8(bytes).is_ok(),
            },
        }
    }
}

fn prepare_import(
    config: &ProductConfig,
    request: &SkillImportRequest,
    personal_root: Option<&Path>,
) -> Result<PreparedImport, String> {
    let (requested_source, source_path, source_bytes, mut entries) = match request.format {
        SkillImportFormat::OpencodeCommand => {
            let (requested, resolved, bytes) = read_source(&request.source)?;
            (requested, resolved, Some(bytes), Vec::new())
        }
        SkillImportFormat::SkillDirectory => {
            let (requested, resolved, entries) = read_source_directory(&request.source)?;
            (requested, resolved, None, entries)
        }
    };
    let workspace_root = resolve_root(config.workspace_root(), false)?;
    let personal_root = personal_root
        .map(|path| resolve_root(path, true))
        .transpose()?;
    let policy = instruction_policy(config);

    let workspace_skills = workspace_root.join(SKILLS_DIRECTORY);
    let personal_skills = personal_root
        .as_ref()
        .map(|root| root.join(PERSONAL_SKILLS_DIRECTORY));
    let target_root = match request.target {
        SkillImportTarget::Workspace => &workspace_skills,
        SkillImportTarget::Personal => personal_skills.as_ref().ok_or_else(|| {
            "cannot determine the Personal root; set an absolute XDG_CONFIG_HOME or HOME".to_owned()
        })?,
    };

    let name_valid = valid_skill_name(&request.name);
    let target_path = if name_valid {
        target_root.join(&request.name)
    } else {
        target_root.clone()
    };
    if target_path.to_str().is_none() {
        return Err(
            "resolved target path is not UTF-8; configure a UTF-8 destination path".to_owned(),
        );
    }
    let mut blockers = Vec::new();
    if !name_valid {
        blockers.push("name must be 1..=64 ASCII lowercase kebab-case characters; no target directory can be selected until it is corrected".to_owned());
    }

    let (skill_text, mut changes) = match request.format {
        SkillImportFormat::OpencodeCommand => {
            let source_text = std::str::from_utf8(source_bytes.as_deref().expect("command bytes"))
                .map_err(|error| {
                    format!("source {} is not UTF-8: {error}", source_path.display())
                })?;
            match convert_opencode_command(
                &request.name,
                request.description.as_deref(),
                source_text,
            ) {
                Ok(conversion) => {
                    blockers.extend(conversion.blockers);
                    if let Some(text) = &conversion.skill_text {
                        entries.push(ImportEntry {
                            path: "SKILL.md".to_owned(),
                            content: ImportContent::File {
                                bytes: text.as_bytes().to_vec(),
                                executable: false,
                            },
                        });
                    }
                    (conversion.skill_text, conversion.changes)
                }
                Err(error) => {
                    blockers.push(error);
                    (None, Vec::new())
                }
            }
        }
        SkillImportFormat::SkillDirectory => {
            if request.description.is_some() {
                blockers.push(
                    "description cannot be overridden when importing a Skill directory".to_owned(),
                );
            }
            let skill_text = directory_text(&entries, "SKILL.md", true, &mut blockers);
            if entries.iter().any(|entry| {
                entry.path == "agents" && !matches!(entry.content, ImportContent::Directory)
            }) {
                blockers.push(
                    "agents must be a directory so the Skill loader can check agents/openai.yaml"
                        .to_owned(),
                );
            }
            let openai_yaml = directory_text(&entries, "agents/openai.yaml", false, &mut blockers);
            let mut changes = Vec::new();
            if let Some(text) = skill_text {
                match validate_skill_directory_import(&request.name, text, openai_yaml) {
                    Ok(validation) => {
                        changes.extend(validation.notes);
                        blockers.extend(validation.blockers);
                    }
                    Err(error) => blockers.push(error),
                }
            }
            if entries.iter().any(|entry| {
                matches!(&entry.content, ImportContent::File { bytes, .. } if std::str::from_utf8(bytes).is_err())
            }) {
                changes.push("Binary files are preserved; skill.read supports UTF-8 text only.".to_owned());
            }
            (skill_text.map(str::to_owned), changes)
        }
    };
    if skill_text.is_none() && blockers.is_empty() {
        blockers.push("conversion did not produce a Skill document".to_owned());
    }
    if request.target == SkillImportTarget::Workspace && policy == "personal" {
        blockers.push("instruction_policy=personal resolves only Personal Skills; select the Personal target or change the policy".to_owned());
    }

    if name_valid {
        let target_exists = match request.target {
            SkillImportTarget::Workspace => {
                skill_entry_exists(&workspace_root, &[".agents", "skills"], &request.name)?
            }
            SkillImportTarget::Personal => skill_entry_exists(
                personal_root
                    .as_deref()
                    .expect("Personal target has a root"),
                &[PERSONAL_SKILLS_DIRECTORY],
                &request.name,
            )?,
        };
        if target_exists {
            blockers.push(format!(
                "target already exists and will not be replaced: {}",
                target_path.display()
            ));
        }

        match request.target {
            SkillImportTarget::Personal if policy != "personal" => {
                if skill_entry_exists(&workspace_root, &[".agents", "skills"], &request.name)? {
                    blockers.push(format!(
                        "the Workspace entry {} takes precedence over this Personal Skill",
                        workspace_skills.join(&request.name).display()
                    ));
                }
            }
            SkillImportTarget::Workspace if policy != "personal" => {
                if let Some(root) = personal_root.as_deref()
                    && skill_entry_exists(root, &[PERSONAL_SKILLS_DIRECTORY], &request.name)?
                {
                    changes.push(format!(
                        "the Workspace Skill will take precedence over the Personal entry {}",
                        personal_skills
                            .as_ref()
                            .expect("Personal root has a skills path")
                            .join(&request.name)
                            .display()
                    ));
                }
            }
            _ => {}
        }
    }

    let preview_id = if blockers.is_empty() {
        Some(candidate_id(CandidateBinding {
            request,
            requested_source: &requested_source,
            source_path: &source_path,
            source_bytes: source_bytes.as_deref(),
            entries: &entries,
            target_path: &target_path,
            workspace_root: &workspace_root,
            personal_root: personal_root.as_deref(),
            policy: &policy,
            skill_text: skill_text.as_deref().expect("unblocked candidate has text"),
            changes: &changes,
        }))
    } else {
        None
    };
    let files = entries.iter().map(ImportEntry::preview).collect();
    Ok(PreparedImport {
        preview: SkillImportPreview {
            source_path,
            target_path,
            name: request.name.clone(),
            changes,
            blockers,
            files,
            skill_text,
            preview_id,
            applied: false,
        },
        entries,
    })
}

fn instruction_policy(config: &ProductConfig) -> String {
    let snapshot = config.configuration_snapshot();
    match snapshot.fields.get("instruction_policy") {
        Some(LoadedConfigField::Simple(serde_json::Value::String(policy))) => policy.clone(),
        _ => unreachable!("validated configuration always has an instruction policy"),
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| format!("cannot resolve current directory: {error}"))
    }
}

fn read_source(path: &Path) -> Result<(PathBuf, PathBuf, Vec<u8>), String> {
    let requested = absolute_path(path)?;
    let resolved = fs::canonicalize(&requested)
        .map_err(|error| format!("cannot resolve source {}: {error}", requested.display()))?;
    if resolved.to_str().is_none() {
        return Err("resolved source path is not UTF-8; choose a UTF-8 source path".to_owned());
    }
    let file: File = open(
        &resolved,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|error| format!("cannot open source {}: {error}", resolved.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect source {}: {error}", resolved.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "source is not a regular file: {}",
            resolved.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take((SKILL_INSTRUCTION_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read source {}: {error}", resolved.display()))?;
    if bytes.len() > SKILL_INSTRUCTION_MAX_BYTES {
        return Err(format!(
            "source {} exceeds the {SKILL_INSTRUCTION_MAX_BYTES}-byte limit",
            resolved.display()
        ));
    }
    Ok((requested, resolved, bytes))
}

fn read_source_directory(path: &Path) -> Result<(PathBuf, PathBuf, Vec<ImportEntry>), String> {
    let requested = absolute_path(path)?;
    // Components remove a trailing slash, which otherwise follows a selected symlink.
    let selected: PathBuf = requested.components().collect();
    let metadata = fs::symlink_metadata(&selected)
        .map_err(|error| format!("cannot inspect source {}: {error}", requested.display()))?;
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "source is not a directory (symlinks are not accepted): {}",
            requested.display()
        ));
    }
    let resolved = fs::canonicalize(&selected)
        .map_err(|error| format!("cannot resolve source {}: {error}", requested.display()))?;
    if resolved.to_str().is_none() {
        return Err("resolved source path is not UTF-8; choose a UTF-8 source path".to_owned());
    }
    if resolved.file_name().is_some_and(|name| name == ".git") {
        return Err(format!(".git cannot be imported: {}", resolved.display()));
    }

    let mut directories = vec![(resolved.clone(), String::new())];
    let mut entries = Vec::new();
    let mut total_bytes = 0usize;
    while let Some((directory, prefix)) = directories.pop() {
        let children = fs::read_dir(&directory)
            .map_err(|error| format!("cannot read directory {}: {error}", directory.display()))?;
        for child in children {
            let child = child.map_err(|error| {
                format!(
                    "cannot read directory entry in {}: {error}",
                    directory.display()
                )
            })?;
            if entries.len() == MAX_IMPORT_ENTRIES {
                return Err(format!(
                    "source directory exceeds the {MAX_IMPORT_ENTRIES}-entry limit"
                ));
            }
            let name = child.file_name().into_string().map_err(|_| {
                format!("source entry path is not UTF-8: {}", child.path().display())
            })?;
            let relative = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            WorkspaceRelativePathV1::new(relative.clone()).map_err(|error| {
                format!("source entry has an invalid relative path {relative:?}: {error}")
            })?;
            if name == ".git" {
                return Err(format!(".git cannot be imported: {relative}"));
            }
            let file_type = child
                .file_type()
                .map_err(|error| format!("cannot inspect source entry {relative}: {error}"))?;
            let content = if file_type.is_dir() {
                directories.push((child.path(), relative.clone()));
                ImportContent::Directory
            } else if file_type.is_file() {
                let file: File = open(
                    child.path(),
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                    Mode::empty(),
                )
                .map(File::from)
                .map_err(|error| format!("cannot open source entry {relative}: {error}"))?;
                let metadata = file
                    .metadata()
                    .map_err(|error| format!("cannot inspect source entry {relative}: {error}"))?;
                if !metadata.is_file() {
                    return Err(format!("source entry is not a regular file: {relative}"));
                }
                let remaining = MAX_IMPORT_BYTES - total_bytes;
                let limit = if matches!(relative.as_str(), "SKILL.md" | "agents/openai.yaml") {
                    remaining.min(SKILL_INSTRUCTION_MAX_BYTES)
                } else {
                    remaining
                };
                if metadata.len() > limit as u64 {
                    return Err(import_size_error(&relative, limit));
                }
                let mut bytes = Vec::new();
                file.take((limit + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|error| format!("cannot read source entry {relative}: {error}"))?;
                if bytes.len() > limit {
                    return Err(import_size_error(&relative, limit));
                }
                total_bytes += bytes.len();
                ImportContent::File {
                    bytes,
                    executable: metadata.permissions().mode() & 0o100 != 0,
                }
            } else if file_type.is_symlink() {
                return Err(format!("source entry is a symlink: {relative}"));
            } else {
                return Err(format!("source entry is a special file: {relative}"));
            };
            entries.push(ImportEntry {
                path: relative,
                content,
            });
        }
    }
    entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok((requested, resolved, entries))
}

fn import_size_error(path: &str, limit: usize) -> String {
    if matches!(path, "SKILL.md" | "agents/openai.yaml") && limit == SKILL_INSTRUCTION_MAX_BYTES {
        format!("{path} exceeds the {SKILL_INSTRUCTION_MAX_BYTES}-byte limit")
    } else {
        format!("source directory exceeds the {MAX_IMPORT_BYTES}-byte total limit")
    }
}

fn directory_text<'a>(
    entries: &'a [ImportEntry],
    path: &str,
    required: bool,
    blockers: &mut Vec<String>,
) -> Option<&'a str> {
    match entries.iter().find(|entry| entry.path == path) {
        Some(ImportEntry {
            content: ImportContent::File { bytes, .. },
            ..
        }) => match std::str::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(error) => {
                blockers.push(format!("{path} is not UTF-8: {error}"));
                None
            }
        },
        Some(_) => {
            blockers.push(format!("{path} must be a regular file"));
            None
        }
        None if required => {
            blockers.push(format!("source directory is missing {path}"));
            None
        }
        None => None,
    }
}

// Resolve existing ancestors so the displayed target and preview ID refer to
// the actual destination even when a configured parent path uses a symlink.
fn resolve_root(path: &Path, allow_missing: bool) -> Result<PathBuf, String> {
    let absolute = absolute_path(path)?;
    match fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            return fs::canonicalize(&absolute)
                .map_err(|error| format!("cannot resolve root {}: {error}", absolute.display()));
        }
        Ok(_) => return Err(format!("root is not a directory: {}", absolute.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound && allow_missing => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect root {}: {error}",
                absolute.display()
            ));
        }
    }

    let mut ancestor = absolute.as_path();
    loop {
        ancestor = ancestor
            .parent()
            .ok_or_else(|| format!("cannot find an existing parent of {}", absolute.display()))?;
        match fs::metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => {
                let resolved = fs::canonicalize(ancestor).map_err(|error| {
                    format!("cannot resolve parent {}: {error}", ancestor.display())
                })?;
                let remaining = absolute
                    .strip_prefix(ancestor)
                    .expect("ancestor is a prefix of its original path");
                return Ok(resolved.join(remaining));
            }
            Ok(_) => return Err(format!("parent is not a directory: {}", ancestor.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect parent {}: {error}",
                    ancestor.display()
                ));
            }
        }
    }
}

// An exact probe is required: a bounded Skill catalog can omit a name, and an
// invalid or symlinked entry can still prevent the loader from falling back.
fn skill_entry_exists(root: &Path, components: &[&str], name: &str) -> Result<bool, String> {
    let mut directory = root.to_path_buf();
    for component in std::iter::once(None).chain(components.iter().map(|value| Some(*value))) {
        if let Some(component) = component {
            directory.push(component);
        }
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "Skill root is not a directory: {}",
                    directory.display()
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(format!(
                    "cannot inspect Skill root {}: {error}",
                    directory.display()
                ));
            }
        }
    }
    let entry = directory.join(name);
    match fs::symlink_metadata(&entry) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect Skill entry {}: {error}",
            entry.display()
        )),
    }
}

struct CandidateBinding<'a> {
    request: &'a SkillImportRequest,
    requested_source: &'a Path,
    source_path: &'a Path,
    source_bytes: Option<&'a [u8]>,
    entries: &'a [ImportEntry],
    target_path: &'a Path,
    workspace_root: &'a Path,
    personal_root: Option<&'a Path>,
    policy: &'a str,
    skill_text: &'a str,
    changes: &'a [String],
}

fn candidate_id(binding: CandidateBinding<'_>) -> String {
    fn field(hash: &mut Sha256, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    let mut hash = Sha256::new();
    field(
        &mut hash,
        match binding.request.format {
            SkillImportFormat::OpencodeCommand => b"codepursuit-opencode-command-import-v1",
            SkillImportFormat::SkillDirectory => b"codepursuit-skill-directory-import-v1",
        },
    );
    field(&mut hash, binding.requested_source.as_os_str().as_bytes());
    field(&mut hash, binding.source_path.as_os_str().as_bytes());
    match binding.request.format {
        SkillImportFormat::OpencodeCommand => {
            field(&mut hash, binding.source_bytes.expect("command bytes"));
        }
        SkillImportFormat::SkillDirectory => {
            field(&mut hash, &(binding.entries.len() as u64).to_be_bytes());
            for entry in binding.entries {
                field(&mut hash, entry.path.as_bytes());
                match &entry.content {
                    ImportContent::Directory => field(&mut hash, b"directory"),
                    ImportContent::File { bytes, executable } => {
                        field(&mut hash, b"file");
                        field(&mut hash, if *executable { b"0700" } else { b"0600" });
                        field(&mut hash, bytes);
                    }
                }
            }
        }
    }
    field(&mut hash, binding.request.name.as_bytes());
    field(
        &mut hash,
        match binding.request.target {
            SkillImportTarget::Personal => b"personal",
            SkillImportTarget::Workspace => b"workspace",
        },
    );
    match &binding.request.description {
        None => field(&mut hash, b"none"),
        Some(description) => {
            field(&mut hash, b"some");
            field(&mut hash, description.as_bytes());
        }
    }
    field(&mut hash, binding.target_path.as_os_str().as_bytes());
    field(&mut hash, binding.workspace_root.as_os_str().as_bytes());
    match binding.personal_root {
        None => field(&mut hash, b"no-personal-root"),
        Some(root) => {
            field(&mut hash, b"personal-root");
            field(&mut hash, root.as_os_str().as_bytes());
        }
    }
    field(&mut hash, binding.policy.as_bytes());
    field(&mut hash, binding.skill_text.as_bytes());
    for change in binding.changes {
        field(&mut hash, change.as_bytes());
    }
    format!("sha256:{:x}", hash.finalize())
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

fn publish_skill(target: &Path, entries: &[ImportEntry]) -> Result<(), String> {
    create_parent(target).map_err(|error| {
        format!(
            "cannot create destination parent for {}: {error}",
            target.display()
        )
    })?;
    let parent = target.parent().expect("a Skill target has a parent");
    let parent_file = File::open(parent).map_err(|error| {
        format!(
            "cannot open destination parent {}: {error}",
            parent.display()
        )
    })?;
    publish_in_parent(target, entries, &parent_file)
}

fn publish_in_parent(
    target: &Path,
    entries: &[ImportEntry],
    parent_file: &File,
) -> Result<(), String> {
    let parent = target.parent().expect("a Skill target has a parent");
    let name = target.file_name().expect("a Skill target has a name");
    static NEXT_STAGE: AtomicU64 = AtomicU64::new(1);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut stage_name = OsString::from(".");
    stage_name.push(name);
    stage_name.push(format!(
        ".codepursuit-{}-{timestamp:x}-{}.tmp",
        std::process::id(),
        NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
    ));
    let path = parent.join(&stage_name);
    DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|error| {
            format!(
                "cannot create staging directory {}: {error}",
                path.display()
            )
        })?;
    let mut stage = StageDirectory {
        path,
        published: false,
    };
    fs::set_permissions(&stage.path, fs::Permissions::from_mode(0o700)).map_err(|error| {
        format!(
            "cannot set staging permissions {}: {error}",
            stage.path.display()
        )
    })?;
    for entry in entries {
        let path = stage.path.join(&entry.path);
        match &entry.content {
            ImportContent::Directory => {
                DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o700)))
                    .map_err(|error| {
                        format!("cannot create directory {}: {error}", path.display())
                    })?;
            }
            ImportContent::File { bytes, executable } => {
                let mode = if *executable { 0o700 } else { 0o600 };
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&path)
                    .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
                file.set_permissions(fs::Permissions::from_mode(mode))
                    .and_then(|()| file.write_all(bytes))
                    .and_then(|()| file.sync_all())
                    .map_err(|error| {
                        format!("cannot write and sync {}: {error}", path.display())
                    })?;
            }
        }
    }
    for entry in entries.iter().rev() {
        if matches!(&entry.content, ImportContent::Directory) {
            let path = stage.path.join(&entry.path);
            File::open(&path)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| format!("cannot sync directory {}: {error}", path.display()))?;
        }
    }
    File::open(&stage.path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            format!(
                "cannot sync staging directory {}: {error}",
                stage.path.display()
            )
        })?;
    renameat_with(
        parent_file,
        &stage_name,
        parent_file,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            format!(
                "target already exists and was not replaced: {}",
                target.display()
            )
        } else {
            format!(
                "cannot publish Skill directory {}: {error}",
                target.display()
            )
        }
    })?;
    stage.published = true;
    parent_file.sync_all().map_err(|error| {
        format!(
            "Skill directory {} was created, but its durability could not be confirmed because syncing {} failed: {error}",
            target.display(),
            parent.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_extensions::{load_personal_skill, load_workspace_skill};
    use codepursuit_platform::ManagedWorkspace;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    const SOURCE: &str = "---\ndescription: Review the selected change\n---\n请审阅：$ARGUMENTS\n";
    const SKILL: &str = "---\nname: review-change\ndescription: Review the selected change\n---\nRead the review guide.\n";

    struct Fixture {
        directory: TempDir,
        workspace: PathBuf,
        personal: PathBuf,
        source: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let workspace = directory.path().join("workspace");
            let personal = directory.path().join("personal/codepursuit");
            let source = directory.path().join("review.md");
            fs::create_dir(&workspace).unwrap();
            fs::write(&source, SOURCE).unwrap();
            Self {
                directory,
                workspace,
                personal,
                source,
            }
        }

        fn config(&self, policy: &str) -> ProductConfig {
            let mut value: serde_json::Value =
                serde_json::from_str(include_str!("../examples/config.v2.json")).unwrap();
            value["workspace_root"] = serde_json::json!(self.workspace);
            value["instruction_policy"] = serde_json::json!(policy);
            ProductConfig::from_json(&value.to_string()).unwrap()
        }

        fn request(&self, target: SkillImportTarget) -> SkillImportRequest {
            SkillImportRequest {
                format: SkillImportFormat::OpencodeCommand,
                source: self.source.clone(),
                name: "review-change".to_owned(),
                target,
                description: None,
            }
        }

        fn directory_request(&self) -> SkillImportRequest {
            let source = self.directory.path().join("source-skill");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("SKILL.md"), SKILL).unwrap();
            SkillImportRequest {
                format: SkillImportFormat::SkillDirectory,
                source,
                name: "review-change".to_owned(),
                target: SkillImportTarget::Workspace,
                description: None,
            }
        }

        fn preview(
            &self,
            config: &ProductConfig,
            request: &SkillImportRequest,
        ) -> SkillImportPreview {
            preview_with_personal_root(config, request, Some(&self.personal)).unwrap()
        }

        fn apply(
            &self,
            config: &ProductConfig,
            request: &SkillImportRequest,
            id: &str,
        ) -> Result<SkillImportPreview, String> {
            apply_with_personal_root(config, request, id, Some(&self.personal))
        }
    }

    #[test]
    fn preview_is_read_only_and_apply_installs_exact_candidate_for_existing_loader() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.request(SkillImportTarget::Workspace);
        let preview = fixture.preview(&config, &request);
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        assert!(!preview.applied);
        assert_eq!(
            preview.source_path,
            fs::canonicalize(&fixture.source).unwrap()
        );
        assert_eq!(
            preview.target_path,
            fixture.workspace.join(".agents/skills/review-change")
        );
        assert!(preview.skill_text.as_deref().unwrap().contains("请审阅"));
        assert_eq!(preview.files.len(), 1);
        assert_eq!(preview.files[0].path, "SKILL.md");
        assert_eq!(preview.files[0].kind, "file");
        assert_eq!(
            preview.files[0].bytes,
            preview.skill_text.as_ref().unwrap().len() as u64
        );
        assert!(!preview.files[0].executable && preview.files[0].text);
        assert!(!fixture.workspace.join(".agents").exists());
        assert!(!fixture.personal.exists());
        assert_eq!(fs::read_to_string(&fixture.source).unwrap(), SOURCE);

        let applied = fixture
            .apply(&config, &request, preview.preview_id.as_deref().unwrap())
            .unwrap();
        assert!(applied.applied);
        assert_eq!(applied.preview_id, preview.preview_id);
        let skill_file = applied.target_path.join("SKILL.md");
        assert_eq!(
            fs::read_to_string(&skill_file).unwrap(),
            preview.skill_text.unwrap()
        );
        assert_eq!(
            fs::metadata(&applied.target_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&skill_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let workspace =
            ManagedWorkspace::open(&fixture.workspace, config.workspace_id().clone()).unwrap();
        let loaded = load_workspace_skill(&workspace, &request.name).unwrap();
        assert!(loaded.descriptor.disable_model_invocation);
        assert_eq!(loaded.text, fs::read_to_string(&skill_file).unwrap());
        assert_eq!(fs::read_to_string(&fixture.source).unwrap(), SOURCE);
        assert_eq!(
            fs::read_dir(applied.target_path.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        let error = fixture
            .apply(&config, &request, applied.preview_id.as_deref().unwrap())
            .unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(loaded.text, fs::read_to_string(&skill_file).unwrap());
    }

    #[test]
    fn stale_source_options_paths_and_policy_require_a_new_preview() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.request(SkillImportTarget::Workspace);
        let preview = fixture.preview(&config, &request);
        let id = preview.preview_id.as_deref().unwrap();

        fs::write(&fixture.source, SOURCE.replace("请审阅", "请重新审阅")).unwrap();
        assert!(
            fixture
                .apply(&config, &request, id)
                .unwrap_err()
                .contains("new preview")
        );
        fs::write(&fixture.source, SOURCE).unwrap();

        let another_source = fixture.directory.path().join("another.md");
        fs::write(&another_source, SOURCE).unwrap();
        let mut other_request = request.clone();
        other_request.source = another_source;
        assert!(
            fixture
                .apply(&config, &other_request, id)
                .unwrap_err()
                .contains("new preview")
        );
        other_request = request.clone();
        other_request.description = Some("An explicit description".to_owned());
        assert!(
            fixture
                .apply(&config, &other_request, id)
                .unwrap_err()
                .contains("new preview")
        );
        let changed_policy = fixture.config("disabled");
        assert!(
            fixture
                .apply(&changed_policy, &request, id)
                .unwrap_err()
                .contains("new preview")
        );

        let other_personal = fixture.directory.path().join("different/codepursuit");
        let error =
            apply_with_personal_root(&config, &request, id, Some(&other_personal)).unwrap_err();
        assert!(error.contains("new preview"), "{error}");
        assert!(!fixture.workspace.join(".agents").exists());
        assert!(!fixture.personal.exists());
    }

    #[test]
    fn existing_target_directory_file_and_symlink_are_never_replaced() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let mut request = fixture.request(SkillImportTarget::Workspace);
        let initial = fixture.preview(&config, &request);
        let root = fixture.workspace.join(".agents/skills");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir(root.join(&request.name)).unwrap();
        fs::write(root.join(&request.name).join("keep"), "original").unwrap();
        let error = fixture
            .apply(&config, &request, initial.preview_id.as_deref().unwrap())
            .unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(
            fs::read_to_string(root.join(&request.name).join("keep")).unwrap(),
            "original"
        );

        for (name, create_symlink) in [("occupied-file", false), ("occupied-link", true)] {
            request.name = name.to_owned();
            let path = root.join(name);
            if create_symlink {
                symlink(fixture.directory.path().join("missing"), &path).unwrap();
            } else {
                fs::write(&path, "keep").unwrap();
            }
            let preview = fixture.preview(&config, &request);
            assert!(preview.preview_id.is_none());
            assert!(
                preview
                    .blockers
                    .iter()
                    .any(|blocker| blocker.contains("already exists"))
            );
            assert!(
                fixture
                    .apply(&config, &request, "unused")
                    .unwrap_err()
                    .contains("already exists")
            );
            assert!(fs::symlink_metadata(path).is_ok());
        }
    }

    #[test]
    fn resolution_policy_and_opposite_source_shadow_are_visible() {
        let fixture = Fixture::new();
        let agents = fixture.config("agents");
        let personal_policy = fixture.config("personal");
        let mut request = fixture.request(SkillImportTarget::Personal);
        let project_entry = fixture.workspace.join(".agents/skills/review-change");
        fs::create_dir_all(&project_entry).unwrap();
        let blocked = fixture.preview(&agents, &request);
        assert!(blocked.preview_id.is_none());
        assert!(
            blocked
                .blockers
                .iter()
                .any(|message| message.contains(&project_entry.display().to_string()))
        );

        let preview = fixture.preview(&personal_policy, &request);
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        let applied = fixture
            .apply(
                &personal_policy,
                &request,
                preview.preview_id.as_deref().unwrap(),
            )
            .unwrap();
        let personal =
            ManagedWorkspace::open(&fixture.personal, personal_policy.workspace_id().clone())
                .unwrap();
        let loaded = load_personal_skill(&personal, &request.name).unwrap();
        assert_eq!(Some(loaded.text), applied.skill_text);

        fs::remove_dir(&project_entry).unwrap();
        request.target = SkillImportTarget::Workspace;
        let blocked = fixture.preview(&personal_policy, &request);
        assert!(blocked.preview_id.is_none());
        assert!(
            blocked
                .blockers
                .iter()
                .any(|message| message.contains("instruction_policy=personal"))
        );
        let preview = fixture.preview(&agents, &request);
        let personal_entry = fixture.personal.join("skills/review-change");
        assert!(
            preview
                .changes
                .iter()
                .any(|message| message.contains(&personal_entry.display().to_string()))
        );
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
    }

    #[test]
    fn invalid_roots_and_source_inputs_report_the_actual_problem() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let mut request = fixture.request(SkillImportTarget::Workspace);
        let outside = fixture.directory.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, fixture.workspace.join(".agents")).unwrap();
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(
            error.contains("not a directory") && error.contains(".agents"),
            "{error}"
        );
        assert!(!outside.join("skills").exists());
        fs::remove_file(fixture.workspace.join(".agents")).unwrap();

        fs::write(&fixture.source, [0xff]).unwrap();
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("UTF-8")
        );
        fs::write(&fixture.source, vec![b'x'; SKILL_INSTRUCTION_MAX_BYTES + 1]).unwrap();
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("exceeds")
        );
        request.source = outside;
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("regular file")
        );
        assert!(!fixture.workspace.join(".agents").exists());
    }

    #[test]
    fn non_utf8_resolved_source_or_target_is_rejected_without_creation() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let mut request = fixture.request(SkillImportTarget::Workspace);
        let non_utf8_source = fixture
            .directory
            .path()
            .join(OsString::from_vec(b"source-\xff.md".to_vec()));
        fs::write(&non_utf8_source, SOURCE).unwrap();
        request.source = non_utf8_source;
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(error.contains("source path is not UTF-8"), "{error}");
        let error = fixture.apply(&config, &request, "unused").unwrap_err();
        assert!(error.contains("source path is not UTF-8"), "{error}");
        assert!(!fixture.workspace.join(".agents").exists());

        let non_utf8_parent = fixture
            .directory
            .path()
            .join(OsString::from_vec(b"parent-\xff".to_vec()));
        let actual_workspace = non_utf8_parent.join("workspace");
        fs::create_dir_all(&actual_workspace).unwrap();
        let alias = fixture.directory.path().join("workspace-alias");
        symlink(&non_utf8_parent, &alias).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../examples/config.v2.json")).unwrap();
        value["workspace_root"] = serde_json::json!(alias.join("workspace"));
        value["instruction_policy"] = serde_json::json!("agents");
        let config = ProductConfig::from_json(&value.to_string()).unwrap();
        request.source = fixture.source.clone();
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(error.contains("target path is not UTF-8"), "{error}");
        let error = fixture.apply(&config, &request, "unused").unwrap_err();
        assert!(error.contains("target path is not UTF-8"), "{error}");
        assert!(!actual_workspace.join(".agents").exists());
        assert!(!fixture.personal.exists());
    }

    #[test]
    fn directory_import_preserves_bytes_empty_directories_and_owner_execution() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.directory_request();
        for directory in ["agents", "assets", "empty/nested", "scripts"] {
            fs::create_dir_all(request.source.join(directory)).unwrap();
        }
        fs::write(
            request.source.join("agents/openai.yaml"),
            "interface:\n  display_name: Review Change\n",
        )
        .unwrap();
        let binary = [0, 0xff, 1, 2];
        fs::write(request.source.join("assets/data.bin"), binary).unwrap();
        fs::write(
            request.source.join("scripts/review.sh"),
            b"#!/bin/sh\necho review\n",
        )
        .unwrap();
        fs::set_permissions(
            request.source.join("scripts/review.sh"),
            fs::Permissions::from_mode(0o751),
        )
        .unwrap();
        fs::set_permissions(
            request.source.join("assets/data.bin"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        fs::set_permissions(
            request.source.join("empty"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let preview = fixture.preview(&config, &request);
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        assert_eq!(preview.skill_text.as_deref(), Some(SKILL));
        let paths: Vec<_> = preview
            .files
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "SKILL.md",
                "agents",
                "agents/openai.yaml",
                "assets",
                "assets/data.bin",
                "empty",
                "empty/nested",
                "scripts",
                "scripts/review.sh"
            ]
        );
        let asset = preview
            .files
            .iter()
            .find(|entry| entry.path == "assets/data.bin")
            .unwrap();
        assert_eq!(
            (
                asset.kind.as_str(),
                asset.bytes,
                asset.executable,
                asset.text
            ),
            ("file", 4, false, false)
        );
        let script = preview
            .files
            .iter()
            .find(|entry| entry.path == "scripts/review.sh")
            .unwrap();
        assert_eq!(
            (script.kind.as_str(), script.executable, script.text),
            ("file", true, true)
        );
        let empty = preview
            .files
            .iter()
            .find(|entry| entry.path == "empty/nested")
            .unwrap();
        assert_eq!((empty.kind.as_str(), empty.bytes), ("directory", 0));
        assert!(
            preview
                .changes
                .iter()
                .any(|change| change.contains("UTF-8"))
        );
        assert!(!fixture.workspace.join(".agents").exists());

        let applied = fixture
            .apply(&config, &request, preview.preview_id.as_deref().unwrap())
            .unwrap();
        assert!(applied.applied);
        assert_eq!(
            fs::read(applied.target_path.join("assets/data.bin")).unwrap(),
            binary
        );
        assert_eq!(
            fs::read(applied.target_path.join("scripts/review.sh")).unwrap(),
            b"#!/bin/sh\necho review\n".to_vec()
        );
        assert_eq!(
            fs::read_to_string(applied.target_path.join("SKILL.md")).unwrap(),
            SKILL
        );
        assert_eq!(
            fs::read_to_string(applied.target_path.join("agents/openai.yaml")).unwrap(),
            "interface:\n  display_name: Review Change\n"
        );
        assert_eq!(
            fs::read_dir(applied.target_path.join("empty/nested"))
                .unwrap()
                .count(),
            0
        );
        for (path, mode) in [
            ("", 0o700),
            ("empty", 0o700),
            ("empty/nested", 0o700),
            ("assets/data.bin", 0o600),
            ("scripts/review.sh", 0o700),
            ("SKILL.md", 0o600),
        ] {
            assert_eq!(
                fs::metadata(applied.target_path.join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                mode
            );
        }
        assert_eq!(
            fs::metadata(request.source.join("scripts/review.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o751
        );
        assert_eq!(
            fs::metadata(request.source.join("assets/data.bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            fs::metadata(request.source.join("empty"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::read(request.source.join("assets/data.bin")).unwrap(),
            binary
        );
        assert_eq!(
            fs::read(request.source.join("scripts/review.sh")).unwrap(),
            b"#!/bin/sh\necho review\n".to_vec()
        );
        assert_eq!(
            fs::read_dir(request.source.join("empty/nested"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            fs::read_to_string(request.source.join("SKILL.md")).unwrap(),
            SKILL
        );
        let workspace =
            ManagedWorkspace::open(&fixture.workspace, config.workspace_id().clone()).unwrap();
        assert_eq!(
            load_workspace_skill(&workspace, &request.name)
                .unwrap()
                .text,
            SKILL
        );
    }

    #[test]
    fn directory_preview_id_rejects_content_execution_and_manifest_changes() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.directory_request();
        let support = request.source.join("support");
        fs::write(&support, b"first").unwrap();
        fs::set_permissions(&support, fs::Permissions::from_mode(0o600)).unwrap();
        let preview = fixture.preview(&config, &request);
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        let id = preview.preview_id.as_deref().unwrap();

        fs::write(&support, b"other").unwrap();
        assert!(
            fixture
                .apply(&config, &request, id)
                .unwrap_err()
                .contains("new preview")
        );
        fs::write(&support, b"first").unwrap();
        fs::set_permissions(&support, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            fixture
                .apply(&config, &request, id)
                .unwrap_err()
                .contains("new preview")
        );
        fs::set_permissions(&support, fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir(request.source.join("empty")).unwrap();
        assert!(
            fixture
                .apply(&config, &request, id)
                .unwrap_err()
                .contains("new preview")
        );
        fs::remove_dir(request.source.join("empty")).unwrap();
        fs::remove_file(&support).unwrap();
        assert!(
            fixture
                .apply(&config, &request, id)
                .unwrap_err()
                .contains("new preview")
        );
        fs::create_dir(&support).unwrap();
        assert!(
            fixture
                .apply(&config, &request, id)
                .unwrap_err()
                .contains("new preview")
        );
        assert!(!fixture.workspace.join(".agents").exists());
    }

    #[test]
    fn directory_import_checks_the_policy_that_will_be_loaded() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.directory_request();
        let agents = request.source.join("agents");
        fs::write(&agents, "file blocking policy lookup").unwrap();
        let blocked = fixture.preview(&config, &request);
        assert!(blocked.preview_id.is_none());
        assert!(blocked.blockers[0].contains("agents/openai.yaml"));
        fs::remove_file(&agents).unwrap();
        fs::create_dir(&agents).unwrap();
        let policy = agents.join("openai.yaml");
        fs::write(&policy, "policy: {allow_implicit_invocation: false}").unwrap();
        let preview = fixture.preview(&config, &request);
        let id = preview.preview_id.unwrap();
        fs::write(&policy, "policy: {allow_implicit_invocation: true}").unwrap();
        assert!(
            fixture
                .apply(&config, &request, &id)
                .unwrap_err()
                .contains("new preview")
        );
        assert!(!preview.target_path.exists());
        fs::write(&policy, vec![b' '; SKILL_INSTRUCTION_MAX_BYTES + 1]).unwrap();
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(error.contains("agents/openai.yaml exceeds"), "{error}");
    }

    #[test]
    fn directory_publication_uses_the_prepared_candidate_after_source_removal() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.directory_request();
        fs::write(request.source.join("support"), b"prepared bytes").unwrap();
        let prepared = prepare_import(&config, &request, Some(&fixture.personal)).unwrap();
        assert!(prepared.preview.blockers.is_empty());
        fs::remove_dir_all(&request.source).unwrap();
        publish_skill(&prepared.preview.target_path, &prepared.entries).unwrap();
        assert_eq!(
            fs::read(prepared.preview.target_path.join("support")).unwrap(),
            b"prepared bytes".to_vec()
        );
    }

    #[test]
    fn directory_import_blocks_invalid_metadata_and_unsupported_filesystem_entries() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let mut request = fixture.directory_request();
        request.description = Some("override".to_owned());
        let blocked = fixture.preview(&config, &request);
        assert!(blocked.preview_id.is_none());
        assert!(
            blocked
                .blockers
                .iter()
                .any(|blocker| blocker.contains("description"))
        );
        request.description = None;
        request.name = "different".to_owned();
        assert!(fixture.preview(&config, &request).preview_id.is_none());
        request.name = "review-change".to_owned();
        fs::write(
            request.source.join("SKILL.md"),
            SKILL.replace("description:", "model: unsupported\ndescription:"),
        )
        .unwrap();
        let blocked = fixture.preview(&config, &request);
        assert!(blocked.preview_id.is_none());
        assert!(
            blocked
                .blockers
                .iter()
                .any(|blocker| blocker.contains("model")),
            "{:?}",
            blocked.blockers
        );
        fs::write(request.source.join("SKILL.md"), SKILL).unwrap();
        fs::create_dir(request.source.join("agents")).unwrap();
        fs::write(
            request.source.join("agents/openai.yaml"),
            "policy:\n  allow_implicit_invocation: true\n  unknown_rule: false\n",
        )
        .unwrap();
        let blocked = fixture.preview(&config, &request);
        assert!(blocked.preview_id.is_none());
        assert!(
            blocked
                .blockers
                .iter()
                .any(|blocker| blocker.contains("policy")),
            "{:?}",
            blocked.blockers
        );
        fs::remove_dir_all(request.source.join("agents")).unwrap();

        let link = request.source.join("link");
        symlink("SKILL.md", &link).unwrap();
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("symlink")
        );
        fs::remove_file(link).unwrap();
        let socket_path = request.source.join("socket");
        let socket = UnixListener::bind(&socket_path).unwrap();
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("special file")
        );
        drop(socket);
        fs::remove_file(socket_path).unwrap();
        fs::create_dir(request.source.join(".git")).unwrap();
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains(".git")
        );
        fs::remove_dir(request.source.join(".git")).unwrap();
        let invalid = request.source.join("bad\\name");
        fs::write(&invalid, b"x").unwrap();
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("invalid relative path")
        );
        fs::remove_file(invalid).unwrap();
        let selected_link = fixture.directory.path().join("selected-link");
        symlink(&request.source, &selected_link).unwrap();
        request.source = PathBuf::from(format!("{}/", selected_link.display()));
        assert!(
            preview_with_personal_root(&config, &request, Some(&fixture.personal))
                .unwrap_err()
                .contains("symlinks")
        );
        assert!(!fixture.workspace.join(".agents").exists());
    }

    #[test]
    fn directory_import_rejects_entry_and_byte_limits() {
        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.directory_request();
        for index in 0..MAX_IMPORT_ENTRIES - 1 {
            fs::write(request.source.join(format!("file-{index:04}")), []).unwrap();
        }
        assert_eq!(
            fixture.preview(&config, &request).files.len(),
            MAX_IMPORT_ENTRIES
        );
        fs::write(request.source.join("one-too-many"), []).unwrap();
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(error.contains("1024-entry"), "{error}");

        let fixture = Fixture::new();
        let config = fixture.config("agents");
        let request = fixture.directory_request();
        File::create(request.source.join("large.bin"))
            .unwrap()
            .set_len(MAX_IMPORT_BYTES as u64 + 1)
            .unwrap();
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(
            error.contains(&format!("{MAX_IMPORT_BYTES}-byte total")),
            "{error}"
        );
        fs::remove_file(request.source.join("large.bin")).unwrap();
        fs::write(
            request.source.join("SKILL.md"),
            vec![b'x'; SKILL_INSTRUCTION_MAX_BYTES + 1],
        )
        .unwrap();
        let error =
            preview_with_personal_root(&config, &request, Some(&fixture.personal)).unwrap_err();
        assert!(
            error.contains(&format!("{SKILL_INSTRUCTION_MAX_BYTES}-byte")),
            "{error}"
        );
        assert!(!fixture.workspace.join(".agents").exists());
    }

    #[test]
    fn published_directory_is_kept_when_real_parent_sync_fails() {
        let fixture = Fixture::new();
        let target = fixture.workspace.join("installed");
        // Linux permits renameat through an O_PATH directory descriptor, while
        // fsync on that same real descriptor fails with EBADF after the rename.
        let path_only: File = open(
            &fixture.workspace,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
        .into();
        let entries = [ImportEntry {
            path: "SKILL.md".to_owned(),
            content: ImportContent::File {
                bytes: b"published body".to_vec(),
                executable: false,
            },
        }];
        let error = publish_in_parent(&target, &entries, &path_only).unwrap_err();
        assert!(
            error.contains("was created") && error.contains("durability"),
            "{error}"
        );
        assert!(error.contains(&target.display().to_string()), "{error}");
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "published body"
        );
        assert_eq!(fs::read_dir(&fixture.workspace).unwrap().count(), 1);
    }
}
