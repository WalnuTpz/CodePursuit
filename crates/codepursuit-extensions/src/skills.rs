use crate::{ExtensionLoadError, read_optional_workspace_text};
use codepursuit_core::{ProviderModelIdentity, WorkspaceRelativePathV1};
use codepursuit_platform::{ManagedWorkspace, WorkspaceEntryKind, WorkspaceFsError};
use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::path::PathBuf;

/// The project-local directory containing discoverable Skills.
pub const SKILLS_DIRECTORY: &str = ".agents/skills";
/// Personal Skills live outside the project and are rooted at `~/.config/codepursuit`.
pub const PERSONAL_SKILLS_DIRECTORY: &str = "skills";

/// Maximum bytes per Skill document or invocation sidecar.
pub const SKILL_INSTRUCTION_MAX_BYTES: usize = 64 * 1024;
/// Leaves room for source, path, and truncation markers within the 64 KiB ToolResult text limit.
pub const SKILL_RESOURCE_MAX_BYTES: usize = 48 * 1024;

const MAX_DISCOVERED_SKILLS: usize = 128;
const SKILL_DOCUMENT_NAME: &str = "SKILL.md";

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    #[serde(
        default,
        rename = "disable-model-invocation",
        deserialize_with = "deserialize_boolean"
    )]
    disable_model_invocation: bool,
    #[serde(default, deserialize_with = "deserialize_coding_role")]
    coding: Option<CodingRolePreferences>,
    #[serde(default, deserialize_with = "documentary_string")]
    license: bool,
    #[serde(default, deserialize_with = "documentary_string")]
    compatibility: bool,
    #[serde(default, deserialize_with = "skill_metadata")]
    metadata: SkillMetadata,
    #[serde(flatten)]
    unsupported: BTreeMap<StrictString, IgnoredAny>,
}

fn documentary_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    StrictString::deserialize(d).map(|_| true)
}

#[derive(Debug, Default)]
struct SkillMetadata {
    has_documentation: bool,
    autoinvoke: Option<bool>,
}

fn policy_mapping<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<StrictString, serde_json::Value>, D::Error> {
    Option::deserialize(d)?.ok_or_else(|| serde::de::Error::custom("expected a mapping, got null"))
}

fn skill_metadata<'de, D: serde::Deserializer<'de>>(d: D) -> Result<SkillMetadata, D::Error> {
    let mut metadata = SkillMetadata::default();
    for (StrictString(key), value) in policy_mapping(d)? {
        if key == "opencode/autoinvoke" {
            // OpenCode also accepts 0/1 and string values in portable string metadata.
            let flag = match &value {
                serde_json::Value::Bool(value) => Some(*value),
                serde_json::Value::Number(number) => match number.as_u64() {
                    Some(0) => Some(false),
                    Some(1) => Some(true),
                    _ => None,
                },
                serde_json::Value::String(text) => {
                    match text.trim().to_ascii_lowercase().as_str() {
                        "true" | "yes" | "on" | "1" => Some(true),
                        "false" | "no" | "off" | "0" => Some(false),
                        _ => None,
                    }
                }
                _ => None,
            };
            metadata.autoinvoke = Some(flag.ok_or_else(|| {
                serde::de::Error::custom(
                    "metadata.opencode/autoinvoke must be a boolean, 0/1 or a boolean string",
                )
            })?);
        } else if value.is_string() {
            metadata.has_documentation = true;
        } else {
            return Err(serde::de::Error::custom(format!(
                "metadata field {key:?} must be a string"
            )));
        }
    }
    Ok(metadata)
}

fn deserialize_boolean<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BooleanVisitor;

    impl serde::de::Visitor<'_> for BooleanVisitor {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a boolean")
        }

        fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
            Ok(value)
        }
    }

    deserializer.deserialize_any(BooleanVisitor)
}

/// Provider settings selected explicitly for a new coding child.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingRolePreferences {
    #[serde(default, deserialize_with = "deserialize_coding_model")]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_coding_effort")]
    pub effort: CodingRoleEffort,
}

/// A missing effort inherits; YAML null omits it; a string is an exact token.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CodingRoleEffort {
    #[default]
    Inherit,
    Default,
    Exact(String),
}

fn deserialize_coding_role<'de, D>(
    deserializer: D,
) -> Result<Option<CodingRolePreferences>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<CodingRolePreferences>::deserialize(deserializer)?
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("coding must be a mapping"))
}

fn deserialize_coding_model<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let StrictString(value) = StrictString::deserialize(deserializer)?;
    ProviderModelIdentity::new(value.clone()).map_err(<D::Error as serde::de::Error>::custom)?;
    Ok(Some(value))
}

fn deserialize_coding_effort<'de, D>(deserializer: D) -> Result<CodingRoleEffort, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(StrictString(value)) = Option::<StrictString>::deserialize(deserializer)? else {
        return Ok(CodingRoleEffort::Default);
    };
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(serde::de::Error::custom(
            "native reasoning effort must be a non-empty ASCII token of at most 64 bytes",
        ));
    }
    Ok(CodingRoleEffort::Exact(value))
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StrictString(String);

impl<'de> Deserialize<'de> for StrictString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StringVisitor;

        impl<'value> serde::de::Visitor<'value> for StringVisitor {
            type Value = StrictString;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictString(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictString(value))
            }
        }

        deserializer.deserialize_any(StringVisitor)
    }
}

/// Metadata advertised for one valid project Skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    Personal,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDescriptor {
    pub name: String,
    pub description: String,
    /// When true, this Skill requires a user's explicit selection in the current Turn.
    pub disable_model_invocation: bool,
    /// Local explanation for restrictions beyond the native manual-only flag.
    pub invocation_note: Option<String>,
    /// Populated only when the merged listing also found a valid personal version.
    pub shadowed_personal_path: Option<PathBuf>,
    pub coding: Option<CodingRolePreferences>,
    /// Path relative to the selected source root.
    pub path: WorkspaceRelativePathV1,
    pub source: SkillSource,
    /// For local UI display only. Skill reads must use the anchored root.
    pub local_path: PathBuf,
}

/// The selected Skill descriptor and its complete original `SKILL.md` text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub descriptor: SkillDescriptor,
    pub text: String,
}

/// One bounded UTF-8 body or support-file read under a selected Skill directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkillResource {
    pub relative_path: String,
    pub text: String,
    pub truncated: bool,
    pub offset: u64,
    pub read_version: String,
    pub next_offset: Option<u64>,
}

/// Bounded metadata discovery results. Individual invalid documents are reported in `issues`;
/// filesystem errors opening the discovery root or traversing it remain errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCatalog {
    pub skills: Vec<SkillDescriptor>,
    pub issues: Vec<String>,
    pub truncated: bool,
    /// Project directories that claim a valid Skill name but failed to load.
    /// They mask a personal Skill with the same name.
    pub shadowed_names: Vec<String>,
}

/// Combines source catalogs with project-first resolution. Invalid project
/// directories also mask personal entries, so a broken project override is
/// visible instead of silently changing which Skill is selected.
pub fn merge_skill_catalogs(
    mut workspace: SkillCatalog,
    mut personal: SkillCatalog,
) -> SkillCatalog {
    let mut selected = workspace
        .skills
        .iter_mut()
        .map(|skill| (skill.name.as_str(), &mut skill.shadowed_personal_path))
        .collect::<BTreeMap<_, _>>();
    personal.skills.retain(|skill| {
        if let Some(path) = selected.get_mut(skill.name.as_str()) {
            **path = Some(skill.local_path.clone());
            return false;
        }
        !workspace.shadowed_names.contains(&skill.name)
    });
    workspace.skills.append(&mut personal.skills);
    workspace
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    workspace.issues.append(&mut personal.issues);
    workspace.shadowed_names.sort();
    workspace.shadowed_names.dedup();
    workspace.truncated |= personal.truncated;
    workspace
}

/// Discovers project-first metadata from the project and optional personal root.
/// Personal names that may be shadowed by entries past a truncated project
/// listing are checked by an exact, confined directory probe.
pub fn discover_merged_skills(
    workspace: &ManagedWorkspace,
    personal: Option<&ManagedWorkspace>,
) -> Result<SkillCatalog, ExtensionLoadError> {
    let mut project = discover_workspace_skills(workspace)?;
    let Some(personal) = personal else {
        return Ok(project);
    };
    let personal = match discover_personal_skills(personal) {
        Ok(personal) => personal,
        Err(error) => {
            project.issues.push(format!("personal Skills: {error}"));
            return Ok(project);
        }
    };
    let known = project
        .skills
        .iter()
        .map(|skill| skill.name.clone())
        .chain(project.shadowed_names.iter().cloned())
        .collect::<std::collections::BTreeSet<_>>();
    for skill in &personal.skills {
        if known.contains(&skill.name) {
            continue;
        }
        match skill_directory_exists(workspace, &skill.name) {
            Ok(false) => {}
            Ok(true) => match load_workspace_skill(workspace, &skill.name) {
                Ok(project_skill) => project.skills.push(project_skill.descriptor),
                Err(error) => {
                    project.issues.push(error.to_string());
                    project.shadowed_names.push(skill.name.clone());
                }
            },
            Err(error) => {
                project.issues.push(format!(
                    "project Skill {:?} could not be checked; personal entry hidden: {error}",
                    skill.name
                ));
                project.shadowed_names.push(skill.name.clone());
            }
        }
    }
    Ok(merge_skill_catalogs(project, personal))
}

/// Loads one project-first Skill. An existing but invalid project directory
/// returns its error and never falls back to a personal Skill.
pub fn load_merged_skill(
    workspace: &ManagedWorkspace,
    personal: Option<&ManagedWorkspace>,
    name: &str,
) -> Result<LoadedSkill, ExtensionLoadError> {
    validate_requested_name(name)?;
    if skill_directory_exists(workspace, name)? {
        return load_workspace_skill(workspace, name);
    }
    personal
        .map(|root| load_personal_skill(root, name))
        .unwrap_or_else(|| {
            Err(ExtensionLoadError::SkillNotFound {
                name: name.to_owned(),
            })
        })
}

fn skill_directory_exists(
    workspace: &ManagedWorkspace,
    name: &str,
) -> Result<bool, ExtensionLoadError> {
    let directory = workspace_path(&format!("{SKILLS_DIRECTORY}/{name}"));
    match workspace.list_bounded(Some(&directory), 1) {
        Ok(_) => Ok(true),
        Err(error) if workspace_error_is_not_found(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Discovers immediate `<name>/SKILL.md` documents below the project-local Skill directory.
///
/// Discovery reads each selected document up to `SKILL_INSTRUCTION_MAX_BYTES` to parse its YAML
/// frontmatter and checks the optional bounded `agents/openai.yaml` policy. The caller owns
/// the trust decision about whether this catalog should be requested or advertised.
pub fn discover_workspace_skills(
    workspace: &ManagedWorkspace,
) -> Result<SkillCatalog, ExtensionLoadError> {
    discover_skills_at(workspace, SKILLS_DIRECTORY, SkillSource::Workspace)
}

/// Discovers immediate `<name>/SKILL.md` documents below a personal Skill root.
pub fn discover_personal_skills(
    workspace: &ManagedWorkspace,
) -> Result<SkillCatalog, ExtensionLoadError> {
    discover_skills_at(workspace, PERSONAL_SKILLS_DIRECTORY, SkillSource::Personal)
}

fn discover_skills_at(
    workspace: &ManagedWorkspace,
    directory: &str,
    source_kind: SkillSource,
) -> Result<SkillCatalog, ExtensionLoadError> {
    let skills_root = workspace_path(directory);
    let mut skills = Vec::new();
    let mut issues = Vec::new();
    let mut shadowed_names = Vec::new();
    let listing = match workspace.list_bounded(Some(&skills_root), MAX_DISCOVERED_SKILLS) {
        Ok(listing) => listing,
        Err(error) if workspace_error_is_not_found(&error) => {
            return Ok(SkillCatalog {
                skills,
                issues,
                truncated: false,
                shadowed_names,
            });
        }
        Err(error) => return Err(error.into()),
    };

    for entry in listing.entries() {
        if entry.kind() != WorkspaceEntryKind::Directory {
            continue;
        }
        let Some(directory_name) = entry.name().to_str() else {
            issues.push(format!(
                "{directory}/{}/SKILL.md: directory name is not valid UTF-8",
                entry.name().to_string_lossy()
            ));
            continue;
        };
        if !valid_skill_name(directory_name) {
            issues.push(format!(
                "{directory}/{directory_name}/{SKILL_DOCUMENT_NAME}: directory name is not valid lowercase kebab-case"
            ));
            continue;
        }
        let source = skill_document_path(directory, directory_name);
        let text =
            match read_optional_workspace_text(workspace, &source, SKILL_INSTRUCTION_MAX_BYTES) {
                Ok(Some(text)) => text,
                Ok(None) => {
                    if source_kind == SkillSource::Workspace {
                        issues.push(format!("{}: missing SKILL.md", source.as_str()));
                        shadowed_names.push(directory_name.to_owned());
                    }
                    continue;
                }
                Err(error) => {
                    issues.push(skill_issue(&source, &error));
                    if source_kind == SkillSource::Workspace {
                        shadowed_names.push(directory_name.to_owned());
                    }
                    continue;
                }
            };
        match parse_descriptor(workspace, &source, directory_name, &text, source_kind) {
            Ok(descriptor) => skills.push(descriptor),
            Err(error) => {
                issues.push(skill_issue(&source, &error));
                if source_kind == SkillSource::Workspace {
                    shadowed_names.push(directory_name.to_owned());
                }
            }
        }
    }

    skills.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(SkillCatalog {
        skills,
        issues,
        truncated: listing.was_truncated(),
        shadowed_names,
    })
}

/// Loads exactly one validated project Skill document by its advertised directory name.
pub fn load_workspace_skill(
    workspace: &ManagedWorkspace,
    name: &str,
) -> Result<LoadedSkill, ExtensionLoadError> {
    load_skill_at(workspace, SKILLS_DIRECTORY, name, SkillSource::Workspace)
}

/// Loads exactly one validated personal Skill document by its advertised directory name.
pub fn load_personal_skill(
    workspace: &ManagedWorkspace,
    name: &str,
) -> Result<LoadedSkill, ExtensionLoadError> {
    load_skill_at(
        workspace,
        PERSONAL_SKILLS_DIRECTORY,
        name,
        SkillSource::Personal,
    )
}

/// Reads one bounded UTF-8 page of a Skill document or support file, confined to its Skill directory.
/// `None` selects `SKILL.md`; continue a truncated read with its `next_offset` and `read_version`.
pub fn read_skill_resource(
    workspace: &ManagedWorkspace,
    descriptor: &SkillDescriptor,
    relative_path: Option<&str>,
    offset: u64,
    read_version: Option<&str>,
) -> Result<LoadedSkillResource, ExtensionLoadError> {
    let relative_path = relative_path.unwrap_or(SKILL_DOCUMENT_NAME);
    let relative = WorkspaceRelativePathV1::new(relative_path.to_owned()).map_err(|error| {
        ExtensionLoadError::SkillResource {
            source: descriptor.path.clone(),
            reason: format!("resource path must be a canonical relative path: {error}"),
        }
    })?;
    let skill_directory = descriptor
        .path
        .as_str()
        .rsplit_once('/')
        .map(|(directory, _)| directory)
        .expect("a validated Skill document path has a parent directory");
    let source = WorkspaceRelativePathV1::new(format!("{skill_directory}/{}", relative.as_str()))
        .map_err(|error| ExtensionLoadError::SkillResource {
        source: descriptor.path.clone(),
        reason: format!("resource path escapes its Skill directory: {error}"),
    })?;
    if offset > 0 && read_version.is_none() {
        return Err(ExtensionLoadError::SkillResource {
            source,
            reason: "read_version is required when continuing from a nonzero offset".to_owned(),
        });
    }
    let window = match workspace.read_byte_window(
        &source,
        offset,
        NonZeroUsize::new(SKILL_RESOURCE_MAX_BYTES).expect("Skill resource bound is nonzero"),
    ) {
        Ok(window) => window,
        Err(error) if workspace_error_is_not_found(&error) => {
            return Err(ExtensionLoadError::SkillResource {
                source,
                reason: "file does not exist".to_owned(),
            });
        }
        Err(WorkspaceFsError::ExpectedBaseConflict) => {
            return Err(ExtensionLoadError::SkillResource {
                source,
                reason:
                    "resource changed while reading; restart with offset 0 and omit read_version"
                        .to_owned(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    if read_version.is_some_and(|expected| expected != window.read_version()) {
        return Err(ExtensionLoadError::SkillResource {
            source,
            reason: "resource changed between pages; restart with offset 0 and omit read_version"
                .to_owned(),
        });
    }
    if offset > window.size_bytes() {
        return Err(ExtensionLoadError::SkillResource {
            source,
            reason: "offset is past the end of the resource".to_owned(),
        });
    }

    let bytes = window.bytes();
    if offset > 0
        && bytes
            .first()
            .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
    {
        return Err(ExtensionLoadError::SkillResource {
            source,
            reason: "offset is not a UTF-8 character boundary".to_owned(),
        });
    }
    let raw_next_offset = offset.saturating_add(bytes.len() as u64);
    let more_bytes = raw_next_offset < window.size_bytes();
    let mut page = bytes.to_vec();
    let text = match std::str::from_utf8(&page) {
        Ok(text) => text.to_owned(),
        Err(error) if error.error_len().is_none() && more_bytes => {
            page.truncate(error.valid_up_to());
            std::str::from_utf8(&page)
                .expect("the incomplete trailing UTF-8 sequence was excluded")
                .to_owned()
        }
        Err(_) => return Err(ExtensionLoadError::InvalidUtf8 { source }),
    };
    let next_offset = offset.saturating_add(page.len() as u64);
    let next_offset = (next_offset < window.size_bytes()).then_some(next_offset);
    Ok(LoadedSkillResource {
        relative_path: relative.as_str().to_owned(),
        text,
        truncated: next_offset.is_some(),
        offset,
        read_version: window.read_version().to_owned(),
        next_offset,
    })
}

fn load_skill_at(
    workspace: &ManagedWorkspace,
    directory: &str,
    name: &str,
    source_kind: SkillSource,
) -> Result<LoadedSkill, ExtensionLoadError> {
    validate_requested_name(name)?;
    let source = skill_document_path(directory, name);
    let Some(text) = read_optional_workspace_text(workspace, &source, SKILL_INSTRUCTION_MAX_BYTES)?
    else {
        return Err(ExtensionLoadError::SkillNotFound {
            name: name.to_owned(),
        });
    };
    let descriptor = parse_descriptor(workspace, &source, name, &text, source_kind)?;
    Ok(LoadedSkill { descriptor, text })
}

fn parse_descriptor(
    workspace: &ManagedWorkspace,
    source: &WorkspaceRelativePathV1,
    directory_name: &str,
    text: &str,
    source_kind: SkillSource,
) -> Result<SkillDescriptor, ExtensionLoadError> {
    let directory = source
        .as_str()
        .strip_suffix(SKILL_DOCUMENT_NAME)
        .expect("Skill document path");
    let sidecar_path = workspace_path(&format!("{directory}agents/openai.yaml"));
    let sidecar =
        read_optional_workspace_text(workspace, &sidecar_path, SKILL_INSTRUCTION_MAX_BYTES)
            .map_err(|error| {
                invalid_skill(source, format!("cannot read agents/openai.yaml: {error}"))
            })?;
    let skill = parse_skill_directory(directory_name, text, sidecar.as_deref())
        .map_err(|reason| invalid_skill(source, reason))?;
    // An unsupported user-invocable setting can also forbid explicit selection.
    if skill
        .frontmatter
        .unsupported
        .keys()
        .any(|key| key.0 == "user-invocable")
    {
        return Err(invalid_skill(
            source,
            "user-invocable is unsupported. Remove it only if users may select this Skill."
                .to_owned(),
        ));
    }
    let frontmatter = skill.frontmatter;
    let reasons = skill
        .restrictions
        .into_iter()
        .chain(skill.blockers.iter().map(String::as_str))
        .collect::<Vec<_>>();
    Ok(SkillDescriptor {
        name: frontmatter.name,
        description: frontmatter.description,
        disable_model_invocation: frontmatter.disable_model_invocation || !reasons.is_empty(),
        invocation_note: (!reasons.is_empty()).then(|| reasons.join(", ")),
        shadowed_personal_path: None,
        coding: frontmatter.coding,
        path: source.clone(),
        source: source_kind,
        local_path: workspace.root_path().join(source.as_str()),
    })
}

/// Parses preferences from the original captured Skill text, without reading its source file.
pub fn coding_role_preferences(text: &str) -> Result<Option<CodingRolePreferences>, String> {
    Ok(parse_skill_frontmatter(text)?.coding)
}

/// Notes and blockers for adopting an existing Skill directory without conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDirectoryValidation {
    pub notes: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Default, Deserialize)]
struct SkillSidecar {
    #[serde(default, deserialize_with = "sidecar_interface")]
    interface: bool,
    #[serde(default, deserialize_with = "policy_mapping")]
    policy: BTreeMap<StrictString, serde_json::Value>,
    #[serde(flatten)]
    unsupported: BTreeMap<StrictString, IgnoredAny>,
}

fn sidecar_interface<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Option::<BTreeMap<StrictString, IgnoredAny>>::deserialize(d)
        .map_err(|error| serde::de::Error::custom(format!("interface must be a mapping: {error}")))?
        .map(|_| true)
        .ok_or_else(|| serde::de::Error::custom("interface must be a mapping"))
}

/// Validate the same metadata used by discovery and by exact Skill reads.
pub fn validate_skill_directory_import(
    name: &str,
    text: &str,
    openai_yaml: Option<&str>,
) -> Result<SkillDirectoryValidation, String> {
    let skill = parse_skill_directory(name, text, openai_yaml)?;
    let mut notes = Vec::new();
    for (key, present) in [
        ("license", skill.frontmatter.license),
        ("compatibility", skill.frontmatter.compatibility),
        ("metadata", skill.frontmatter.metadata.has_documentation),
    ] {
        if present {
            notes.push(format!(
                "SKILL.md field {key:?} is preserved as documentation and is not consumed."
            ));
        }
    }
    if skill.has_interface {
        notes
            .push("agents/openai.yaml interface fields are preserved but not consumed.".to_owned());
    }
    let mut restrictions = skill.restrictions;
    if skill.frontmatter.disable_model_invocation {
        restrictions.push("disable-model-invocation: true");
    }
    if !restrictions.is_empty() {
        notes.push(format!("Manual-only ({})", restrictions.join(", ")));
    }
    Ok(SkillDirectoryValidation {
        notes,
        blockers: skill.blockers,
    })
}

struct SkillDirectory {
    frontmatter: SkillFrontmatter,
    has_interface: bool,
    restrictions: Vec<&'static str>,
    blockers: Vec<String>,
}

fn parse_skill_directory(
    name: &str,
    text: &str,
    openai_yaml: Option<&str>,
) -> Result<SkillDirectory, String> {
    let frontmatter = parse_skill_frontmatter(text)?;
    if frontmatter.name != name {
        return Err(format!(
            "name {:?} must match directory {:?}",
            frontmatter.name, name
        ));
    }

    let mut blockers = Vec::new();
    // Each source can require explicit selection. A permissive setting only
    // affects its own source and never clears a restriction from another.
    let mut restrictions = Vec::new();
    let mut has_interface = false;
    for StrictString(key) in frontmatter.unsupported.keys() {
        blockers.push(format!("SKILL.md frontmatter field {key:?} is unsupported. Remove it or reconfigure its behavior manually."));
    }
    if frontmatter.metadata.autoinvoke == Some(false) {
        restrictions.push("metadata.opencode/autoinvoke: false");
    }

    if let Some(yaml) = openai_yaml {
        let sidecar = serde_saphyr::from_str_with_options::<Option<SkillSidecar>>(
            yaml,
            serde_saphyr::options! {
                merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
            },
        )
        .map_err(|error| format!("invalid agents/openai.yaml: {error}"))?
        .ok_or_else(|| "invalid agents/openai.yaml: expected a mapping".to_owned())?;
        has_interface = sidecar.interface;
        for (StrictString(key), value) in sidecar.policy {
            if key == "allow_implicit_invocation" {
                match value.as_bool() {
                    Some(false) => restrictions
                        .push("agents/openai.yaml policy.allow_implicit_invocation: false"),
                    Some(true) => {}
                    None => {
                        return Err(
                            "agents/openai.yaml policy.allow_implicit_invocation must be a boolean"
                                .to_owned(),
                        );
                    }
                }
            } else {
                blockers.push(format!("agents/openai.yaml policy field {key:?} is unsupported. Reconfigure it before use."));
            }
        }
        for StrictString(key) in sidecar.unsupported.keys() {
            blockers.push(format!("agents/openai.yaml field {key:?} is unsupported. Remove it or reconfigure its behavior manually."));
        }
    }
    Ok(SkillDirectory {
        frontmatter,
        has_interface,
        restrictions,
        blockers,
    })
}

/// A preview of one OpenCode command converted to a manually invoked Skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSkillConversion {
    pub skill_text: Option<String>,
    pub changes: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Default)]
struct CommandFrontmatter {
    description: Option<CommandDescription>,
    other_fields: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CommandDescription {
    Text(StrictString),
    Other(IgnoredAny),
}

impl<'de> Deserialize<'de> for CommandFrontmatter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FrontmatterVisitor;

        impl<'de> Visitor<'de> for FrontmatterVisitor {
            type Value = CommandFrontmatter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a mapping with string keys")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut frontmatter = CommandFrontmatter::default();
                while let Some(StrictString(key)) = map.next_key()? {
                    if key == "description" {
                        frontmatter.description = Some(map.next_value()?);
                    } else {
                        map.next_value::<IgnoredAny>()?;
                        frontmatter.other_fields.push(key);
                    }
                }
                Ok(frontmatter)
            }
        }

        deserializer.deserialize_any(FrontmatterVisitor)
    }
}

/// Converts the contents of one OpenCode Markdown command to a Skill preview.
///
/// Incompatible source syntax and metadata are returned as blockers. A candidate
/// can be shown with metadata blockers, but must only be adopted with no blockers.
pub fn convert_opencode_command(
    name: &str,
    description: Option<&str>,
    text: &str,
) -> Result<CommandSkillConversion, String> {
    let mut result = CommandSkillConversion {
        skill_text: None,
        changes: Vec::new(),
        blockers: Vec::new(),
    };
    if text.len() > SKILL_INSTRUCTION_MAX_BYTES {
        result.blockers.push(format!(
            "Source command is {} bytes; the limit is {SKILL_INSTRUCTION_MAX_BYTES} bytes.",
            text.len()
        ));
        return Ok(result);
    }

    let (frontmatter, body) = if text
        .split_inclusive('\n')
        .next()
        .is_some_and(|line| trim_line_ending(line) == "---")
    {
        let (yaml, body) = match split_frontmatter(text) {
            Ok(parts) => parts,
            Err(reason) => {
                result
                    .blockers
                    .push(format!("Source frontmatter: {reason}."));
                return Ok(result);
            }
        };
        // A merge key is itself source metadata; expanding it would hide that field.
        let options = serde_saphyr::options! {
            merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        };
        let frontmatter: CommandFrontmatter =
            match serde_saphyr::from_str_with_options(yaml, options) {
                Ok(frontmatter) => frontmatter,
                Err(error) => {
                    result
                        .blockers
                        .push(format!("Invalid source YAML frontmatter: {error}"));
                    return Ok(result);
                }
            };
        (frontmatter, body)
    } else {
        (CommandFrontmatter::default(), text)
    };

    for field in &frontmatter.other_fields {
        result.blockers.push(format!(
            "Source frontmatter field {field:?} is unsupported; remove it or reconfigure its behavior manually."
        ));
    }
    let selected_description = match (description, frontmatter.description) {
        (Some(description), _) => {
            result
                .changes
                .push("Use the supplied description override.".to_owned());
            Some(description.to_owned())
        }
        (None, Some(CommandDescription::Text(StrictString(description)))) => {
            result
                .changes
                .push("Use the source frontmatter description.".to_owned());
            Some(description)
        }
        (None, Some(CommandDescription::Other(_))) => {
            result.blockers.push(
                "Source description must be a string; correct it or supply a description override."
                    .to_owned(),
            );
            None
        }
        (None, None) => {
            result.blockers.push(
                "Source description is missing; add it or supply a description override."
                    .to_owned(),
            );
            None
        }
    };

    let valid_name = valid_skill_name(name);
    if !valid_name {
        result.blockers.push(format!(
            "Skill name {name:?} must be ASCII lowercase kebab-case and 1..=64 characters."
        ));
    }
    result.changes.push(format!(
        "Set the Skill name to {name:?} and disable model invocation."
    ));

    let (body, template_blockers, has_arguments, escaped_dollars) =
        convert_command_body(body.trim());
    let template_valid = template_blockers.is_empty();
    result.blockers.extend(template_blockers);
    let mut body = body;
    if template_valid {
        if has_arguments {
            result
                .changes
                .push("Convert raw $ARGUMENTS to the Skill template placeholder.".to_owned());
        } else {
            body.push_str("\n\n$ARGUMENTS");
            result.changes.push(
                "Append a blank line and $ARGUMENTS because the source has no argument placeholder."
                    .to_owned(),
            );
        }
        if escaped_dollars != 0 {
            result.changes.push(format!(
                "Escape {escaped_dollars} literal dollar sign(s) as $$ in the Skill template."
            ));
        }
    }

    // Use the existing Skill parser for description validation even when the
    // requested name is invalid, so both corrections can be reported together.
    let validation_name = if valid_name { name } else { "command-import" };
    let quoted_name = serde_json::to_string(validation_name)
        .map_err(|error| format!("Cannot encode Skill name: {error}"))?;
    let quoted_description =
        serde_json::to_string(selected_description.as_deref().unwrap_or(""))
            .map_err(|error| format!("Cannot encode Skill description: {error}"))?;
    let candidate = format!(
        "---\nname: {quoted_name}\ndescription: {quoted_description}\ndisable-model-invocation: true\n---\n{body}"
    );
    let skill_valid = match parse_skill_frontmatter(&candidate) {
        Ok(_) => true,
        Err(reason) => {
            if selected_description.is_some() {
                result.blockers.push(format!("Invalid Skill: {reason}."));
            }
            false
        }
    };
    let size_valid = candidate.len() <= SKILL_INSTRUCTION_MAX_BYTES;
    if !size_valid {
        result.blockers.push(format!(
            "Converted Skill is {} bytes; the limit is {SKILL_INSTRUCTION_MAX_BYTES} bytes.",
            candidate.len()
        ));
    }
    if valid_name && skill_valid && size_valid && template_valid {
        result.skill_text = Some(candidate);
    }
    Ok(result)
}

fn convert_command_body(body: &str) -> (String, Vec<String>, bool, usize) {
    let mut converted = String::with_capacity(body.len());
    let mut blockers = Vec::new();
    let mut seen = BTreeSet::new();
    let mut offset = 0;
    let mut line = 1;
    let mut has_arguments = false;
    let mut escaped_dollars = 0;

    while offset < body.len() {
        let rest = &body[offset..];
        let ch = rest.chars().next().expect("offset is inside the body");
        if rest.starts_with("!`") {
            let blocker = format!(
                "Body line {line} contains a dynamic shell block (!`); rewrite it manually."
            );
            if seen.insert(blocker.clone()) {
                blockers.push(blocker);
            }
        }
        if ch == '$' {
            if let Some(after) = rest.strip_prefix("$ARGUMENTS") {
                let previous = body[..offset].chars().next_back();
                let next = after.chars().next();
                let indexed = after.strip_prefix('[').is_some_and(|index| {
                    index
                        .find(['\n', ']'])
                        .is_some_and(|end| index.as_bytes()[end] == b']')
                });
                let joined = previous.is_some_and(is_template_identifier_character)
                    || next.is_some_and(is_template_identifier_character);
                if indexed || joined {
                    let blocker = if indexed {
                        format!(
                            "Body line {line} uses $ARGUMENTS[...] indexing; rewrite it manually."
                        )
                    } else {
                        format!(
                            "Body line {line} joins $ARGUMENTS to identifier text; separate or rewrite it manually."
                        )
                    };
                    if seen.insert(blocker.clone()) {
                        blockers.push(blocker);
                    }
                    converted.push_str("$ARGUMENTS");
                } else {
                    converted.push_str("$ARGUMENTS");
                    has_arguments = true;
                }
                offset += "$ARGUMENTS".len();
                continue;
            }
            if rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                let end = 1 + rest.as_bytes()[1..]
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .count();
                let argument = &rest[..end];
                let blocker = format!(
                    "Body line {line} uses positional argument {argument}; OpenCode and Skill positions differ, so rewrite it manually."
                );
                if seen.insert(blocker.clone()) {
                    blockers.push(blocker);
                }
                converted.push_str(argument);
                offset += end;
                continue;
            }
            converted.push_str("$$");
            escaped_dollars += 1;
        } else {
            converted.push(ch);
            if ch == '\n' {
                line += 1;
            }
        }
        offset += ch.len_utf8();
    }
    (converted, blockers, has_arguments, escaped_dollars)
}

fn is_template_identifier_character(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn parse_skill_frontmatter(text: &str) -> Result<SkillFrontmatter, String> {
    let yaml = extract_frontmatter(text)?;
    // A YAML merge must not hide an unsupported policy field.
    let frontmatter: SkillFrontmatter = serde_saphyr::from_str_with_options(
        yaml,
        serde_saphyr::options! {
            merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        },
    )
    .map_err(|error| format!("invalid YAML frontmatter: {error}"))?;
    if !valid_skill_name(&frontmatter.name) {
        return Err(format!(
            "name must be ASCII lowercase kebab-case and 1..=64 characters, got {:?}",
            frontmatter.name
        ));
    }
    let description_length = frontmatter.description.chars().count();
    if frontmatter.description.trim().is_empty() {
        return Err("description must not be empty".to_owned());
    }
    if description_length > 1024 {
        return Err(format!(
            "description must be 1..=1024 characters, got {description_length}"
        ));
    }
    Ok(frontmatter)
}

fn validate_requested_name(name: &str) -> Result<(), ExtensionLoadError> {
    if valid_skill_name(name) {
        return Ok(());
    }
    Err(ExtensionLoadError::InvalidSkillName {
        name: name.to_owned(),
    })
}

pub fn valid_skill_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 || !name.is_ascii() {
        return false;
    }
    let bytes = name.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    if bytes
        .iter()
        .any(|byte| !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && *byte != b'-')
    {
        return false;
    }
    !name.contains("--")
}

fn extract_frontmatter(text: &str) -> Result<&str, String> {
    split_frontmatter(text).map(|(frontmatter, _)| frontmatter)
}

fn split_frontmatter(text: &str) -> Result<(&str, &str), String> {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err("missing YAML frontmatter opening delimiter".to_owned());
    };
    if trim_line_ending(first) != "---" {
        return Err("YAML frontmatter must start with ---".to_owned());
    }

    let start = first.len();
    let mut offset = start;
    for line in lines {
        let end = offset + line.len();
        if trim_line_ending(line) == "---" {
            return Ok((&text[start..offset], &text[end..]));
        }
        offset = end;
    }
    Err("missing YAML frontmatter closing delimiter".to_owned())
}

fn trim_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn skill_document_path(directory: &str, name: &str) -> WorkspaceRelativePathV1 {
    workspace_path(&format!("{directory}/{name}/{SKILL_DOCUMENT_NAME}"))
}

fn workspace_path(value: &str) -> WorkspaceRelativePathV1 {
    WorkspaceRelativePathV1::new(value.to_owned()).expect("canonical Skill path")
}

fn invalid_skill(source: &WorkspaceRelativePathV1, reason: String) -> ExtensionLoadError {
    ExtensionLoadError::InvalidSkill {
        source: source.clone(),
        reason,
    }
}

fn skill_issue(source: &WorkspaceRelativePathV1, error: &ExtensionLoadError) -> String {
    let reason = match error {
        ExtensionLoadError::InvalidSkill { reason, .. } => reason.clone(),
        ExtensionLoadError::ContentTooLarge { maximum, .. } => {
            format!("document exceeds the {maximum}-byte bound")
        }
        ExtensionLoadError::InvalidUtf8 { .. } => "document is not valid UTF-8".to_owned(),
        other => other.to_string(),
    };
    format!("{}: {reason}", source.as_str())
}

fn workspace_error_is_not_found(error: &WorkspaceFsError) -> bool {
    matches!(
        error,
        WorkspaceFsError::Io { errno, .. }
            if std::io::Error::from_raw_os_error(*errno).kind() == ErrorKind::NotFound
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::WorkspaceId;
    use std::fs;

    fn with_skill(text: &str, check: impl FnOnce(&ManagedWorkspace)) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".agents/skills/reviewer/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        let workspace = ManagedWorkspace::open(
            directory.path(),
            WorkspaceId::new("coding-role-fixture").unwrap(),
        )
        .unwrap();
        check(&workspace);
    }

    #[test]
    fn skill_directory_import_accepts_installed_skill_installer_structure() {
        // The metadata and interface follow the installed skill-installer; the body is minimal.
        let text = concat!(
            "---\n",
            "name: skill-installer\n",
            "description: Install Codex skills into $CODEX_HOME/skills from a curated list or a GitHub repo path.\n",
            "metadata:\n",
            "  short-description: Install curated skills from openai/skills or other repos\n",
            "---\n",
            "\n# Skill Installer\n\nUse scripts/install-skill-from-github.py.\n",
        )
        .to_owned();
        let sidecar = concat!(
            "interface:\n",
            "  display_name: \"Skill Installer\"\n",
            "  short_description: \"Install curated skills from openai/skills or other repos\"\n",
            "  icon_small: \"./assets/skill-installer-small.svg\"\n",
            "  icon_large: \"./assets/skill-installer.png\"\n",
        )
        .to_owned();
        let original_text = text.clone();
        let original_sidecar = sidecar.clone();
        let result =
            validate_skill_directory_import("skill-installer", &text, Some(&sidecar)).unwrap();
        assert!(result.blockers.is_empty(), "{:?}", result.blockers);
        assert!(result.notes.iter().any(|note| note.contains("metadata")));
        assert!(
            result
                .notes
                .iter()
                .any(|note| { note.contains("interface") && note.contains("not consumed") })
        );
        assert!(
            !parse_skill_frontmatter(&text)
                .unwrap()
                .disable_model_invocation
        );
        assert_eq!(text, original_text);
        assert_eq!(sidecar, original_sidecar);
    }

    #[test]
    fn skill_directory_import_accepts_native_fields_and_no_sidecar() {
        for disable in ["false", "true"] {
            let text = format!(
                "---\nname: reviewer\ndescription: Reviews code.\ndisable-model-invocation: {disable}\ncoding: {{model: model-v2, effort: high}}\nlicense: MIT\ncompatibility: Codex and CLI\nmetadata: {{author: Example, version: '1.0'}}\n---\n  保留 $HOME 和 $ARGUMENTS\r\n"
            );
            let original = text.clone();
            let result = validate_skill_directory_import("reviewer", &text, None).unwrap();
            assert!(result.blockers.is_empty(), "{:?}", result.blockers);
            for field in ["license", "compatibility", "metadata"] {
                assert!(result.notes.iter().any(|note| note.contains(field)));
            }
            assert_eq!(
                parse_skill_frontmatter(&text)
                    .unwrap()
                    .disable_model_invocation,
                disable == "true"
            );
            assert_eq!(text, original);
        }

        let basic = "---\nname: reviewer\ndescription: Reviews code.\n---\nbody\n";
        let result = validate_skill_directory_import("reviewer", basic, None).unwrap();
        assert!(result.notes.is_empty());
        assert!(result.blockers.is_empty());
    }

    #[test]
    fn skill_directory_import_blocks_unknown_frontmatter_and_allowed_tools() {
        let text = concat!(
            "---\nname: reviewer\ndescription: Reviews.\n",
            "allowed-tools: Bash(git:*)\nmodel: custom\nhooks: {}\ncontext: fork\n",
            "<<: {custom-field: value}\n",
            "---\nbody\n",
        );
        let result = validate_skill_directory_import("reviewer", text, None).unwrap();
        assert_eq!(result.blockers.len(), 5, "{:?}", result.blockers);
        for field in ["allowed-tools", "model", "hooks", "context", "<<"] {
            assert!(
                result
                    .blockers
                    .iter()
                    .any(|blocker| blocker.contains(&format!("{field:?}"))),
                "{field}: {:?}",
                result.blockers
            );
        }
    }

    #[test]
    fn skill_directory_import_blocks_unmapped_policy_dependencies_and_unknown_fields() {
        let text = "---\nname: reviewer\ndescription: Reviews.\n---\nbody\n";
        let sidecar = concat!(
            "interface: {display_name: Reviewer, future_option: {value: 1}}\n",
            "policy: {allow_implicit_invocation: false, custom_policy: true}\n",
            "dependencies: {tools: [{type: mcp, value: example}]}\n",
            "custom: [one, two]\n",
            "<<: {another: value}\n",
        );
        let result = validate_skill_directory_import("reviewer", text, Some(sidecar)).unwrap();
        assert_eq!(result.blockers.len(), 4, "{:?}", result.blockers);
        for field in ["custom_policy", "dependencies", "custom", "<<"] {
            assert!(
                result.blockers.iter().any(|blocker| {
                    blocker.contains("agents/openai.yaml")
                        && blocker.contains(&format!("{field:?}"))
                }),
                "{field}: {:?}",
                result.blockers
            );
        }
        assert!(
            result
                .notes
                .iter()
                .any(|note| note.contains("not consumed"))
        );
    }

    #[test]
    fn skill_directory_import_uses_existing_frontmatter_and_name_rules() {
        for (name, text, expected) in [
            (
                "other",
                "---\nname: reviewer\ndescription: Reviews.\n---\nbody\n",
                "must match directory",
            ),
            ("reviewer", "body without frontmatter", "frontmatter"),
            (
                "reviewer",
                "---\nname: reviewer\ndescription: '  '\n---\nbody\n",
                "description must not be empty",
            ),
            (
                "reviewer",
                "---\nname: reviewer\ndescription: Reviews.\ncoding: {unknown: value}\n---\nbody\n",
                "unknown field",
            ),
            (
                "reviewer",
                "---\nname: reviewer\ndescription: Reviews.\ndisable-model-invocation: 'true'\n---\nbody\n",
                "boolean",
            ),
            (
                "reviewer",
                "---\nname: reviewer\ndescription: [invalid\n---\nbody\n",
                "invalid YAML frontmatter",
            ),
        ] {
            let error = validate_skill_directory_import(name, text, None).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn skill_directory_import_rejects_invalid_documentary_field_types() {
        for (field, expected) in [
            ("license: 42", "license"),
            ("compatibility: null", "compatibility"),
            ("metadata: null", "metadata"),
            ("metadata: {author: 42}", "metadata"),
            ("metadata: {42: author}", "metadata"),
            ("metadata: {author: [one, two]}", "metadata"),
        ] {
            let text = format!("---\nname: reviewer\ndescription: Reviews.\n{field}\n---\nbody\n");
            let error = match validate_skill_directory_import("reviewer", &text, None) {
                Err(error) => error,
                Ok(value) => panic!("{field}: expected an error, got {value:?}"),
            };
            assert!(error.contains(expected), "{field}: {error}");
        }
    }

    #[test]
    fn skill_directory_import_reports_invalid_sidecar() {
        let text = "---\nname: reviewer\ndescription: Reviews.\n---\nbody\n";
        for sidecar in [
            "null",
            "interface: null",
            "interface: [unterminated",
            "interface: true\n",
            "interface: {}\ninterface: {}\n",
            "- not a mapping\n",
        ] {
            let error =
                validate_skill_directory_import("reviewer", text, Some(sidecar)).unwrap_err();
            assert!(error.contains("invalid agents/openai.yaml"), "{error}");
        }
        let error = validate_skill_directory_import("reviewer", text, Some("interface: true\n"))
            .unwrap_err();
        assert!(
            error.contains("interface") && error.contains("mapping"),
            "{error}"
        );
    }

    #[test]
    fn opencode_command_preserves_raw_arguments_and_literal_dollars() {
        let source = concat!(
            "---\r\n",
            "description: 'Inspect \"项目\": carefully'\r\n",
            "---\r\n",
            "  请检查 @README.md。\r\n",
            "输入：$ARGUMENTS / $HOME / $$ / ${SHELL}\r\n ",
        );
        let conversion = convert_opencode_command("inspect", None, source).unwrap();
        assert!(conversion.blockers.is_empty(), "{:?}", conversion.blockers);
        let candidate = conversion.skill_text.unwrap();
        assert_eq!(
            candidate,
            concat!(
                "---\n",
                "name: \"inspect\"\n",
                "description: \"Inspect \\\"项目\\\": carefully\"\n",
                "disable-model-invocation: true\n",
                "---\n",
                "请检查 @README.md。\r\n",
                "输入：$ARGUMENTS / $$HOME / $$$$ / $${SHELL}",
            )
        );
        let frontmatter = parse_skill_frontmatter(&candidate).unwrap();
        assert_eq!(frontmatter.name, "inspect");
        assert_eq!(frontmatter.description, "Inspect \"项目\": carefully");
        assert!(frontmatter.disable_model_invocation);
        assert!(frontmatter.coding.is_none());
    }

    #[test]
    fn opencode_command_adds_raw_arguments_when_absent() {
        let conversion =
            convert_opencode_command("review", Some("Review changes"), " \n check $HOME \n")
                .unwrap();
        assert!(conversion.blockers.is_empty());
        let candidate = conversion.skill_text.unwrap();
        assert!(candidate.ends_with("---\ncheck $$HOME\n\n$ARGUMENTS"));
        assert!(
            conversion
                .changes
                .iter()
                .any(|change| change.contains("Append"))
        );
        assert!(
            parse_skill_frontmatter(&candidate)
                .unwrap()
                .disable_model_invocation
        );
    }

    #[test]
    fn opencode_command_lists_every_unsupported_metadata_field() {
        let source = concat!(
            "---\n",
            "description: Original description\n",
            "name: old-name\n",
            "agent: reviewer\n",
            "model: provider/model\n",
            "subagent: {enabled: true}\n",
            "subtask: false\n",
            "custom: [one, two]\n",
            "---\n",
            "Review $ARGUMENTS\n",
        );
        let conversion =
            convert_opencode_command("review", Some("New description"), source).unwrap();
        assert_eq!(conversion.blockers.len(), 6, "{:?}", conversion.blockers);
        for field in ["name", "agent", "model", "subagent", "subtask", "custom"] {
            assert!(
                conversion
                    .blockers
                    .iter()
                    .any(|blocker| blocker.contains(&format!("{field:?}"))),
                "missing blocker for {field}: {:?}",
                conversion.blockers
            );
        }
        let candidate = conversion.skill_text.unwrap();
        assert!(candidate.contains("description: \"New description\""));
        assert!(!candidate.contains("provider/model"));
        assert!(candidate.ends_with("Review $ARGUMENTS"));

        let merge = convert_opencode_command(
            "review",
            None,
            "---\ndescription: Test\n<<: {model: custom}\n---\nReview",
        )
        .unwrap();
        assert!(
            merge
                .blockers
                .iter()
                .any(|blocker| blocker.contains("\"<<\""))
        );
    }

    #[test]
    fn opencode_command_blocks_incompatible_template_syntax() {
        let source = concat!(
            "$1 then $20\n",
            "$ARGUMENTS[0]\n",
            "prefix$ARGUMENTS\n",
            "$ARGUMENTS_more\n",
            "你$ARGUMENTS\n",
            "!`printf dangerous`",
        );
        let conversion = convert_opencode_command("review", Some("Review"), source).unwrap();
        assert!(conversion.skill_text.is_none());
        assert_eq!(conversion.blockers.len(), 7, "{:?}", conversion.blockers);
        for expected in [
            "positional argument $1",
            "positional argument $20",
            "$ARGUMENTS[...] indexing",
            "Body line 3 joins $ARGUMENTS",
            "Body line 4 joins $ARGUMENTS",
            "Body line 5 joins $ARGUMENTS",
            "dynamic shell block",
        ] {
            assert!(
                conversion
                    .blockers
                    .iter()
                    .any(|blocker| blocker.contains(expected)),
                "missing {expected:?}: {:?}",
                conversion.blockers
            );
        }
    }

    #[test]
    fn opencode_command_requires_complete_mapping_frontmatter() {
        for source in [
            "---\ndescription: Unclosed\nbody",
            "---\njust a scalar\n---\nbody",
            "---\n- list\n---\nbody",
            "---\n\n---\nbody",
            "---\ndescription: one\ndescription: two\n---\nbody",
            "---\ndescription: [unterminated\n---\nbody",
        ] {
            let conversion = convert_opencode_command("review", Some("Review"), source).unwrap();
            assert!(conversion.skill_text.is_none(), "{source:?}");
            assert!(
                conversion
                    .blockers
                    .iter()
                    .any(|blocker| blocker.contains("frontmatter")),
                "{source:?}: {:?}",
                conversion.blockers
            );
        }
    }

    #[test]
    fn opencode_command_validates_name_and_description_with_skill_rules() {
        let missing = convert_opencode_command("review", None, "body").unwrap();
        assert!(missing.skill_text.is_none());
        assert!(
            missing
                .blockers
                .iter()
                .any(|blocker| blocker.contains("missing"))
        );

        let wrong_type = "---\ndescription: [not, a, string]\n---\nbody";
        let conversion = convert_opencode_command("review", None, wrong_type).unwrap();
        assert!(conversion.skill_text.is_none());
        assert!(
            conversion
                .blockers
                .iter()
                .any(|blocker| blocker.contains("must be a string"))
        );
        let overridden = convert_opencode_command("review", Some("Fixed"), wrong_type).unwrap();
        assert!(overridden.blockers.is_empty(), "{:?}", overridden.blockers);
        assert!(
            overridden
                .skill_text
                .unwrap()
                .contains("description: \"Fixed\"")
        );

        let conversion = convert_opencode_command("Bad Name", Some("  "), "body").unwrap();
        assert!(conversion.skill_text.is_none());
        assert!(
            conversion
                .blockers
                .iter()
                .any(|blocker| blocker.contains("Skill name"))
        );
        assert!(
            conversion
                .blockers
                .iter()
                .any(|blocker| blocker.contains("description"))
        );
        let long_description = "字".repeat(1025);
        let conversion =
            convert_opencode_command("review", Some(&long_description), "body").unwrap();
        assert!(conversion.skill_text.is_none());
        assert!(
            conversion
                .blockers
                .iter()
                .any(|blocker| blocker.contains("1024"))
        );
    }

    #[test]
    fn opencode_command_limits_source_and_converted_utf8_bytes() {
        let source = "字".repeat(SKILL_INSTRUCTION_MAX_BYTES / 3 + 1);
        let conversion = convert_opencode_command("review", Some("Review"), &source).unwrap();
        assert!(conversion.skill_text.is_none());
        assert!(
            conversion
                .blockers
                .iter()
                .any(|blocker| blocker.contains("Source command"))
        );

        let source = "$x".repeat(22_000);
        assert!(source.len() < SKILL_INSTRUCTION_MAX_BYTES);
        let conversion = convert_opencode_command("review", Some("Review"), &source).unwrap();
        assert!(conversion.skill_text.is_none());
        assert!(
            conversion
                .blockers
                .iter()
                .any(|blocker| blocker.contains("Converted Skill"))
        );
    }

    #[test]
    fn manual_invocation_metadata_requires_a_boolean() {
        for (field, expected) in [
            ("", false),
            ("disable-model-invocation: false\n", false),
            ("disable-model-invocation: true\n", true),
            ("disable-model-invocation: yes\n", true),
        ] {
            let text = format!(
                "---\nname: reviewer\ndescription: Reviews code.\nmetadata: {{author: example}}\ncoding: {{effort: high}}\n{field}---\nOriginal body.\n"
            );
            with_skill(&text, |workspace| {
                let loaded = load_workspace_skill(workspace, "reviewer").unwrap();
                assert_eq!(loaded.descriptor.disable_model_invocation, expected);
                assert_eq!(
                    discover_workspace_skills(workspace).unwrap().skills[0]
                        .disable_model_invocation,
                    expected
                );
                assert_eq!(
                    coding_role_preferences(&loaded.text).unwrap(),
                    Some(CodingRolePreferences {
                        model: None,
                        effort: CodingRoleEffort::Exact("high".to_owned()),
                    })
                );
            });
        }

        for field in [
            "disable-model-invocation: null",
            "disable-model-invocation: 'true'",
            "disable-model-invocation: 1",
            "disable-model-invocation: []",
        ] {
            let text = format!(
                "---\nname: reviewer\ndescription: Reviews code.\n{field}\n---\nOriginal body.\n"
            );
            with_skill(&text, |workspace| {
                assert!(matches!(
                    load_workspace_skill(workspace, "reviewer"),
                    Err(ExtensionLoadError::InvalidSkill { .. })
                ));
                let catalog = discover_workspace_skills(workspace).unwrap();
                assert!(catalog.skills.is_empty());
                assert_eq!(catalog.issues.len(), 1);
                assert!(coding_role_preferences(&text).is_err());
            });
        }
    }

    #[test]
    fn shared_invocation_flags_can_only_tighten_each_other() {
        for (native, opencode, codex, manual) in [
            (true, "true", true, true),
            (false, "true", false, true),
            (false, "false", true, true),
            (false, "'false'", true, true),
            (false, "' Off '", true, true),
            (false, "0", true, true),
            (false, "true", true, false),
        ] {
            let text = format!(
                "---\nname: reviewer\ndescription: Reviews.\ndisable-model-invocation: {native}\nmetadata: {{author: Example, opencode/autoinvoke: {opencode}}}\n---\nBody"
            );
            let sidecar = format!(
                "interface: {{display_name: Reviewer}}\npolicy: {{allow_implicit_invocation: {codex}}}\n"
            );
            let preview =
                validate_skill_directory_import("reviewer", &text, Some(&sidecar)).unwrap();
            assert!(preview.blockers.is_empty(), "{preview:?}");
            assert_eq!(
                preview
                    .notes
                    .iter()
                    .any(|note| note.contains("Manual-only")),
                manual
            );
            with_skill(&text, |workspace| {
                let agents = workspace.root_path().join(".agents/skills/reviewer/agents");
                fs::create_dir(&agents).unwrap();
                fs::write(agents.join("openai.yaml"), &sidecar).unwrap();
                let loaded = load_workspace_skill(workspace, "reviewer").unwrap();
                assert_eq!(loaded.descriptor.disable_model_invocation, manual, "{text}");
                assert_eq!(loaded.text, text);
                assert_eq!(
                    discover_workspace_skills(workspace).unwrap().skills,
                    [loaded.descriptor]
                );
            });
        }
    }

    #[test]
    fn unsupported_fields_block_import_and_automatic_use_of_copied_skills() {
        for (field, yaml, diagnostic) in [
            ("other_metadata: accepted", None, "other_metadata"),
            ("allowed-tools: Bash", None, "allowed-tools"),
            ("", Some("dependencies: {tools: []}"), "dependencies"),
            ("", Some("policy: {unknown_rule: false}"), "unknown_rule"),
        ] {
            let text = format!("---\nname: reviewer\ndescription: Reviews.\n{field}\n---\nBody");
            let preview = validate_skill_directory_import("reviewer", &text, yaml).unwrap();
            assert!(
                preview
                    .blockers
                    .iter()
                    .any(|issue| issue.contains(diagnostic))
            );
            with_skill(&text, |workspace| {
                if let Some(yaml) = yaml {
                    let agents = workspace.root_path().join(".agents/skills/reviewer/agents");
                    fs::create_dir(&agents).unwrap();
                    fs::write(agents.join("openai.yaml"), yaml).unwrap();
                }
                let loaded = load_workspace_skill(workspace, "reviewer").unwrap();
                assert!(loaded.descriptor.disable_model_invocation);
                assert!(
                    loaded
                        .descriptor
                        .invocation_note
                        .unwrap()
                        .contains(diagnostic)
                );
            });
        }
    }

    #[test]
    fn malformed_or_unreadable_invocation_policies_never_enable_a_skill() {
        const TEXT: &str = "---\nname: reviewer\ndescription: Reviews.\n---\nBody";
        for field in [
            "null",
            "'sometimes'",
            "2",
            "[]",
            "false, opencode/autoinvoke: true",
        ] {
            let text = TEXT.replace(
                "\n---\nBody",
                &format!("\nmetadata: {{opencode/autoinvoke: {field}}}\n---\nBody"),
            );
            assert!(
                validate_skill_directory_import("reviewer", &text, None).is_err(),
                "{field}"
            );
            with_skill(&text, |workspace| {
                assert!(load_workspace_skill(workspace, "reviewer").is_err());
            });
        }
        with_skill(TEXT, |workspace| {
            let agents = workspace.root_path().join(".agents/skills/reviewer/agents");
            fs::create_dir(&agents).unwrap();
            let file = agents.join("openai.yaml");
            for yaml in [
                "policy: null",
                "policy: []",
                "policy: {allow_implicit_invocation: 'false'}",
                "policy: {allow_implicit_invocation: null}",
                "policy: {allow_implicit_invocation: false, allow_implicit_invocation: true}",
            ] {
                assert!(
                    validate_skill_directory_import("reviewer", TEXT, Some(yaml)).is_err(),
                    "{yaml}"
                );
                fs::write(&file, yaml).unwrap();
                assert!(
                    load_workspace_skill(workspace, "reviewer").is_err(),
                    "{yaml}"
                );
            }
            for bytes in [vec![0xff], vec![b' '; SKILL_INSTRUCTION_MAX_BYTES + 1]] {
                fs::write(&file, bytes).unwrap();
                let catalog = discover_workspace_skills(workspace).unwrap();
                assert!(catalog.skills.is_empty());
                assert!(catalog.issues[0].contains("agents/openai.yaml"));
            }
            fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink("../../../../other.yaml", &file).unwrap();
            fs::write(workspace.root_path().join("other.yaml"), "interface: {}").unwrap();
            assert!(load_workspace_skill(workspace, "reviewer").is_err());
        });
    }

    #[test]
    fn coding_preferences_match_discovered_skill_and_captured_text() {
        let cases = [
            ("", None),
            (
                "coding: {}\n",
                Some(CodingRolePreferences {
                    model: None,
                    effort: CodingRoleEffort::Inherit,
                }),
            ),
            (
                "coding: {model: model-v2, effort: null}\n",
                Some(CodingRolePreferences {
                    model: Some("model-v2".to_owned()),
                    effort: CodingRoleEffort::Default,
                }),
            ),
            (
                "coding: {effort: default}\n",
                Some(CodingRolePreferences {
                    model: None,
                    effort: CodingRoleEffort::Exact("default".to_owned()),
                }),
            ),
            (
                "coding: {effort: future_level-2}\n",
                Some(CodingRolePreferences {
                    model: None,
                    effort: CodingRoleEffort::Exact("future_level-2".to_owned()),
                }),
            ),
        ];
        for (coding, expected) in cases {
            let text = format!(
                "---\nname: reviewer\ndescription: Reviews code.\nother_metadata: accepted\n{coding}---\nOriginal body.\n"
            );
            with_skill(&text, |workspace| {
                let loaded = load_workspace_skill(workspace, "reviewer").unwrap();
                assert_eq!(loaded.descriptor.coding, expected);
                assert_eq!(coding_role_preferences(&loaded.text).unwrap(), expected);
                let catalog = discover_workspace_skills(workspace).unwrap();
                assert_eq!(catalog.skills[0].coding, expected);
            });
        }
        let model = "m".repeat(512);
        let effort = "a".repeat(64);
        let text = format!(
            "---\nname: reviewer\ndescription: Reviews.\ncoding: {{model: '{model}', effort: '{effort}'}}\n---\nbody\n"
        );
        with_skill(&text, |workspace| {
            assert_eq!(
                load_workspace_skill(workspace, "reviewer")
                    .unwrap()
                    .descriptor
                    .coding,
                Some(CodingRolePreferences {
                    model: Some(model),
                    effort: CodingRoleEffort::Exact(effort),
                })
            );
        });
    }

    #[test]
    fn invalid_coding_is_rejected_by_loading_and_captured_text_parser() {
        let bad_fields = [
            "coding: null".to_owned(),
            "coding: {unknown: high}".to_owned(),
            "coding: {model: null}".to_owned(),
            "coding: {model: '  '}".to_owned(),
            format!("coding: {{model: '{}'}}", "m".repeat(513)),
            "coding: {effort: ''}".to_owned(),
            "coding: {effort: 'high level'}".to_owned(),
            "coding: {effort: 'é'}".to_owned(),
            format!("coding: {{effort: '{}'}}", "a".repeat(65)),
            "coding: {effort: 42}".to_owned(),
        ];
        for coding in bad_fields {
            let text = format!("---\nname: reviewer\ndescription: Reviews.\n{coding}\n---\nbody\n");
            assert!(coding_role_preferences(&text).is_err(), "{coding}");
            with_skill(&text, |workspace| {
                assert!(
                    load_workspace_skill(workspace, "reviewer").is_err(),
                    "{coding}"
                );
            });
        }
    }
}
