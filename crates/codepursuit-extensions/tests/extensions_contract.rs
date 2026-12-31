use codepursuit_core::{ContextSensitivity, WorkspaceRelativePathV1};
use codepursuit_extensions::{
    ClaudeCompatibility, ExtensionLoadError, InstructionFileKind, InstructionScope,
    LoadedInstruction, PERSONAL_SKILLS_DIRECTORY, PROJECT_INSTRUCTION_MAX_BYTES,
    SKILL_INSTRUCTION_MAX_BYTES, SKILL_RESOURCE_MAX_BYTES, SKILLS_DIRECTORY, SkillCatalog,
    SkillSource, WorkspaceTrust, discover_merged_skills, discover_workspace_skills,
    load_merged_skill, load_personal_skill, load_project_claude_instructions,
    load_project_instructions, load_workspace_skill, read_skill_resource,
};
use codepursuit_platform::{ManagedWorkspace, WorkspaceFsError};
use codepursuit_protocol::WorkspaceId;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-extensions-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn path(value: &str) -> WorkspaceRelativePathV1 {
    WorkspaceRelativePathV1::new(value).unwrap()
}

fn workspace(root: &Path) -> ManagedWorkspace {
    ManagedWorkspace::open(
        root,
        WorkspaceId::new("extensions-test".to_owned()).unwrap(),
    )
    .unwrap()
}

fn skill_path(root: &Path, name: &str) -> PathBuf {
    root.join(SKILLS_DIRECTORY).join(name)
}

fn personal_skill_path(root: &Path, name: &str) -> PathBuf {
    root.join(PERSONAL_SKILLS_DIRECTORY).join(name)
}

fn skill_document(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}")
}

fn write_skill(root: &Path, name: &str, text: impl AsRef<[u8]>) {
    let directory = skill_path(root, name);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("SKILL.md"), text).unwrap();
}

fn write_personal_skill(root: &Path, name: &str, text: impl AsRef<[u8]>) {
    let directory = personal_skill_path(root, name);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("SKILL.md"), text).unwrap();
}

#[test]
fn untrusted_workspace_reads_no_instructions() {
    let directory = TestDirectory::new("untrusted");
    fs::write(directory.path().join("AGENTS.md"), "do not read").unwrap();
    let workspace = workspace(directory.path());

    assert!(
        load_project_instructions(
            &workspace,
            WorkspaceTrust::Untrusted,
            None,
            ClaudeCompatibility::Enabled,
            &BTreeSet::new(),
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn nested_instructions_are_root_to_leaf_and_scoped() {
    let directory = TestDirectory::new("nested");
    fs::create_dir_all(directory.path().join("src/deep")).unwrap();
    fs::create_dir(directory.path().join("unrelated")).unwrap();
    fs::write(directory.path().join("AGENTS.md"), "root").unwrap();
    fs::write(directory.path().join("src/AGENTS.md"), "src").unwrap();
    fs::write(directory.path().join("src/deep/AGENTS.md"), "deep").unwrap();
    fs::write(directory.path().join("unrelated/AGENTS.md"), "other").unwrap();
    let workspace = workspace(directory.path());

    let loaded = load_project_instructions(
        &workspace,
        WorkspaceTrust::Trusted,
        Some(&path("src/deep")),
        ClaudeCompatibility::Disabled,
        &BTreeSet::new(),
    )
    .unwrap();

    assert_eq!(
        loaded
            .iter()
            .map(|item| item.source().as_str())
            .collect::<Vec<_>>(),
        ["AGENTS.md", "src/AGENTS.md", "src/deep/AGENTS.md"]
    );
    assert_eq!(loaded[0].scope(), &InstructionScope::WorkspaceRoot);
    assert_eq!(
        loaded[2].scope(),
        &InstructionScope::Directory(path("src/deep"))
    );
    assert_eq!(loaded[2].sensitivity(), ContextSensitivity::Workspace);
    assert_eq!(loaded[2].maximum_bytes(), PROJECT_INSTRUCTION_MAX_BYTES);
}

#[test]
fn claude_md_requires_explicit_opt_in() {
    let directory = TestDirectory::new("claude");
    fs::write(directory.path().join("AGENTS.md"), "agents").unwrap();
    fs::write(directory.path().join("CLAUDE.md"), "claude").unwrap();
    let workspace = workspace(directory.path());

    let disabled = load_project_instructions(
        &workspace,
        WorkspaceTrust::Trusted,
        None,
        ClaudeCompatibility::Disabled,
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(disabled.len(), 1);

    let enabled = load_project_instructions(
        &workspace,
        WorkspaceTrust::Trusted,
        None,
        ClaudeCompatibility::Enabled,
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(
        enabled
            .iter()
            .map(LoadedInstruction::kind)
            .collect::<Vec<_>>(),
        [
            InstructionFileKind::Agents,
            InstructionFileKind::ClaudeCompatibility
        ]
    );
}

#[test]
fn instruction_loading_cannot_follow_a_symlink_outside_workspace() {
    let directory = TestDirectory::new("symlink");
    let outside = TestDirectory::new("outside");
    fs::write(outside.path().join("AGENTS.md"), "outside").unwrap();
    symlink(outside.path(), directory.path().join("escape")).unwrap();
    let workspace = workspace(directory.path());

    let error = load_project_instructions(
        &workspace,
        WorkspaceTrust::Trusted,
        Some(&path("escape")),
        ClaudeCompatibility::Disabled,
        &BTreeSet::new(),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ExtensionLoadError::Workspace(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
}

#[test]
fn excluded_instruction_is_skipped_before_read_without_hiding_descendants() {
    let directory = TestDirectory::new("instruction-exclusions");
    fs::create_dir_all(directory.path().join("vendor/nested")).unwrap();
    fs::write(directory.path().join("AGENTS.md"), "root").unwrap();
    fs::write(directory.path().join("vendor/AGENTS.md"), [0xff]).unwrap();
    fs::write(directory.path().join("vendor/nested/AGENTS.md"), "nested").unwrap();
    fs::write(directory.path().join("vendor/CLAUDE.md"), [0xff]).unwrap();
    fs::write(
        directory.path().join("vendor/nested/CLAUDE.md"),
        "nested claude",
    )
    .unwrap();
    let workspace = workspace(directory.path());
    let target = path("vendor/nested");
    let exclusions = BTreeSet::from([path("vendor/AGENTS.md"), path("vendor/CLAUDE.md")]);

    assert!(
        load_project_instructions(
            &workspace,
            WorkspaceTrust::Trusted,
            Some(&target),
            ClaudeCompatibility::Enabled,
            &BTreeSet::new(),
        )
        .is_err()
    );
    let loaded = load_project_instructions(
        &workspace,
        WorkspaceTrust::Trusted,
        Some(&target),
        ClaudeCompatibility::Enabled,
        &exclusions,
    )
    .unwrap();
    assert_eq!(
        loaded
            .iter()
            .map(|item| item.source().as_str())
            .collect::<Vec<_>>(),
        [
            "AGENTS.md",
            "vendor/nested/AGENTS.md",
            "vendor/nested/CLAUDE.md"
        ]
    );
    assert!(
        load_project_claude_instructions(
            &workspace,
            WorkspaceTrust::Trusted,
            Some(&target),
            &BTreeSet::new(),
        )
        .is_err()
    );
    let claude = load_project_claude_instructions(
        &workspace,
        WorkspaceTrust::Trusted,
        Some(&target),
        &exclusions,
    )
    .unwrap();
    assert_eq!(claude.len(), 1);
    assert_eq!(claude[0].source().as_str(), "vendor/nested/CLAUDE.md");
}

#[test]
fn absent_skill_root_is_an_empty_catalog() {
    let directory = TestDirectory::new("skills-absent");
    let workspace = workspace(directory.path());

    assert_eq!(
        discover_workspace_skills(&workspace).unwrap(),
        SkillCatalog {
            skills: Vec::new(),
            issues: Vec::new(),
            truncated: false,
            shadowed_names: Vec::new(),
        }
    );
}

#[test]
fn discovery_is_sorted_and_bad_siblings_do_not_abort_valid_skills() {
    let directory = TestDirectory::new("skills-discovery");
    write_skill(
        directory.path(),
        "zeta",
        skill_document("zeta", "Zeta workflow", "z body"),
    );
    write_skill(
        directory.path(),
        "alpha",
        skill_document("alpha", "Alpha workflow", "a body"),
    );
    write_skill(directory.path(), "bad", "not markdown frontmatter");
    fs::create_dir_all(skill_path(directory.path(), "alpha").join("resources")).unwrap();
    fs::write(
        skill_path(directory.path(), "alpha")
            .join("resources")
            .join("guide.txt"),
        "not inspected",
    )
    .unwrap();
    let workspace = workspace(directory.path());

    let catalog = discover_workspace_skills(&workspace).unwrap();
    assert_eq!(
        catalog
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
    assert_eq!(catalog.skills[0].description, "Alpha workflow");
    assert_eq!(
        catalog.skills[0].path,
        path(".agents/skills/alpha/SKILL.md")
    );
    assert!(!catalog.truncated);
    assert_eq!(catalog.issues.len(), 1);
    assert!(catalog.issues[0].contains(".agents/skills/bad/SKILL.md"));
}

#[test]
fn merged_skills_prefer_project_and_probe_same_name_after_truncation() {
    let project = TestDirectory::new("skills-merge-project");
    let personal = TestDirectory::new("skills-merge-personal");
    write_skill(
        project.path(),
        "shared",
        skill_document("shared", "Project version", "project body"),
    );
    for index in 0..128 {
        let name = format!("skill-{index:03}");
        write_skill(
            project.path(),
            &name,
            skill_document(&name, "Additional project workflow", "project body"),
        );
    }
    write_skill(
        project.path(),
        "z-overflow",
        skill_document(
            "z-overflow",
            "Project version past limit",
            "overflow project body",
        ),
    );
    write_personal_skill(
        personal.path(),
        "shared",
        skill_document("shared", "Personal version", "personal body"),
    );
    write_personal_skill(
        personal.path(),
        "personal-only",
        skill_document("personal-only", "Personal only", "private body"),
    );
    write_personal_skill(
        personal.path(),
        "z-overflow",
        skill_document("z-overflow", "Personal version", "personal body"),
    );
    let project = workspace(project.path());
    let personal = workspace(personal.path());

    let catalog = discover_merged_skills(&project, Some(&personal)).unwrap();
    assert!(
        catalog.truncated,
        "project listing must hit its 128-entry bound"
    );
    assert!(
        catalog
            .skills
            .iter()
            .any(|skill| skill.name == "personal-only")
    );
    let shared = catalog
        .skills
        .iter()
        .find(|skill| skill.name == "shared")
        .unwrap();
    assert_eq!(shared.source, SkillSource::Workspace);
    assert!(
        shared
            .local_path
            .ends_with(".agents/skills/shared/SKILL.md")
    );
    let personal_only = catalog
        .skills
        .iter()
        .find(|skill| skill.name == "personal-only")
        .unwrap();
    assert_eq!(personal_only.source, SkillSource::Personal);
    assert!(
        personal_only
            .local_path
            .ends_with("skills/personal-only/SKILL.md")
    );
    assert_eq!(
        load_merged_skill(&project, Some(&personal), "shared")
            .unwrap()
            .text,
        skill_document("shared", "Project version", "project body")
    );
    let late_project_claim = catalog
        .skills
        .iter()
        .find(|skill| skill.name == "z-overflow")
        .expect("the exact probe recovers the project Skill beyond the truncated listing");
    assert_eq!(late_project_claim.source, SkillSource::Workspace);
    assert_eq!(
        load_merged_skill(&project, Some(&personal), "z-overflow")
            .unwrap()
            .text,
        skill_document(
            "z-overflow",
            "Project version past limit",
            "overflow project body"
        )
    );
}

#[test]
fn invalid_project_skill_masks_personal_fallback() {
    let project = TestDirectory::new("skills-broken-override-project");
    let personal = TestDirectory::new("skills-broken-override-personal");
    fs::create_dir_all(skill_path(project.path(), "shared")).unwrap();
    write_personal_skill(
        personal.path(),
        "shared",
        skill_document("shared", "Personal version", "personal body"),
    );
    let project = workspace(project.path());
    let personal = workspace(personal.path());

    let catalog = discover_merged_skills(&project, Some(&personal)).unwrap();
    assert!(catalog.skills.iter().all(|skill| skill.name != "shared"));
    assert!(catalog.shadowed_names.iter().any(|name| name == "shared"));
    assert!(matches!(
        load_merged_skill(&project, Some(&personal), "shared"),
        Err(ExtensionLoadError::SkillNotFound { .. })
    ));
}

#[test]
fn project_symlink_skill_claim_masks_personal_fallback() {
    let project = TestDirectory::new("skills-symlink-override-project");
    let personal = TestDirectory::new("skills-symlink-override-personal");
    let outside = TestDirectory::new("skills-symlink-override-outside");
    write_personal_skill(
        personal.path(),
        "shared",
        skill_document("shared", "Personal version", "personal body"),
    );
    fs::create_dir_all(project.path().join(SKILLS_DIRECTORY)).unwrap();
    fs::create_dir_all(outside.path().join("shared")).unwrap();
    symlink(
        outside.path().join("shared"),
        project.path().join(SKILLS_DIRECTORY).join("shared"),
    )
    .unwrap();
    let project = workspace(project.path());
    let personal = workspace(personal.path());

    let catalog = discover_merged_skills(&project, Some(&personal)).unwrap();
    assert!(catalog.skills.iter().all(|skill| skill.name != "shared"));
    assert!(catalog.shadowed_names.iter().any(|name| name == "shared"));
    assert!(catalog.issues.iter().any(|issue| issue.contains("shared")));
    assert!(matches!(
        load_merged_skill(&project, Some(&personal), "shared"),
        Err(ExtensionLoadError::Workspace(
            WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        ))
    ));
}

#[test]
fn skill_resource_reads_are_confined_text_and_honest_about_bounds() {
    let directory = TestDirectory::new("skill-resource-reader");
    let outside = TestDirectory::new("skill-resource-outside");
    write_personal_skill(
        directory.path(),
        "guide",
        skill_document("guide", "Resource reader", "body"),
    );
    let resources = personal_skill_path(directory.path(), "guide").join("resources");
    fs::create_dir(&resources).unwrap();
    fs::write(resources.join("guide.md"), "resource text").unwrap();
    fs::write(outside.path().join("secret.md"), "outside text").unwrap();
    symlink(
        outside.path().join("secret.md"),
        resources.join("escape.md"),
    )
    .unwrap();
    fs::write(
        resources.join("large.md"),
        vec![b'x'; SKILL_RESOURCE_MAX_BYTES + 1],
    )
    .unwrap();
    let workspace = workspace(directory.path());
    let skill = load_personal_skill(&workspace, "guide").unwrap();

    let resource = read_skill_resource(
        &workspace,
        &skill.descriptor,
        Some("resources/guide.md"),
        0,
        None,
    )
    .unwrap();
    assert_eq!(resource.relative_path, "resources/guide.md");
    assert_eq!(resource.text, "resource text");
    assert!(!resource.truncated);
    assert!(matches!(
        read_skill_resource(&workspace, &skill.descriptor, Some("resources/missing.md"), 0, None),
        Err(ExtensionLoadError::SkillResource { ref reason, .. })
            if reason == "file does not exist"
    ));
    assert!(matches!(
        read_skill_resource(
            &workspace,
            &skill.descriptor,
            Some("../outside/secret.md"),
            0,
            None,
        ),
        Err(ExtensionLoadError::SkillResource { .. })
    ));
    assert!(matches!(
        read_skill_resource(
            &workspace,
            &skill.descriptor,
            Some("resources/escape.md"),
            0,
            None,
        ),
        Err(ExtensionLoadError::Workspace(
            WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        ))
    ));
    let large = read_skill_resource(
        &workspace,
        &skill.descriptor,
        Some("resources/large.md"),
        0,
        None,
    )
    .unwrap();
    assert!(large.truncated);
    assert_eq!(large.text.len(), SKILL_RESOURCE_MAX_BYTES);
    assert!(large.text.chars().all(|character| character == 'x'));
    let next_offset = large
        .next_offset
        .expect("large support file needs another page");
    let tail = read_skill_resource(
        &workspace,
        &skill.descriptor,
        Some("resources/large.md"),
        next_offset,
        Some(&large.read_version),
    )
    .unwrap();
    assert_eq!(tail.offset, SKILL_RESOURCE_MAX_BYTES as u64);
    assert_eq!(tail.text, "x");
    assert!(!tail.truncated);
}

#[test]
fn automatic_skill_read_can_return_a_complete_valid_document_over_one_page() {
    const TAIL: &str = "REQUIRED-TAIL-MARKER";
    let directory = TestDirectory::new("skill-resource-page");
    let header = "---\nname: paged\ndescription: Paged resource\n---\n";
    let prefix_len = SKILL_RESOURCE_MAX_BYTES - 1;
    let body_prefix = "x".repeat(prefix_len - header.len());
    let document = format!("{header}{body_prefix}🧪{TAIL}");
    assert!(document.len() > SKILL_RESOURCE_MAX_BYTES);
    assert!(document.len() <= SKILL_INSTRUCTION_MAX_BYTES);
    write_personal_skill(directory.path(), "paged", &document);
    write_skill(directory.path(), "paged", &document);
    let workspace = workspace(directory.path());
    let skill = load_personal_skill(&workspace, "paged").unwrap();
    let project_skill = load_workspace_skill(&workspace, "paged").unwrap();

    assert_eq!(document[header.len()..].lines().count(), 1);
    let first_page = read_skill_resource(&workspace, &skill.descriptor, None, 0, None).unwrap();
    assert!(first_page.truncated);
    assert_eq!(first_page.text.len(), SKILL_RESOURCE_MAX_BYTES - 1);
    assert!(!first_page.text.ends_with(TAIL));

    let project_first =
        read_skill_resource(&workspace, &project_skill.descriptor, None, 0, None).unwrap();
    let project_next = project_first
        .next_offset
        .expect("project Skill also needs another page");
    let project_tail = read_skill_resource(
        &workspace,
        &project_skill.descriptor,
        None,
        project_next,
        Some(&project_first.read_version),
    )
    .unwrap();
    assert_eq!(
        format!("{}{}", project_first.text, project_tail.text),
        document
    );
    assert!(!project_tail.truncated);

    let version = first_page.read_version.clone();
    let next_offset = first_page
        .next_offset
        .expect("large document needs another page");

    let changed = document.replacen(TAIL, "CHANGED-TAIL-MARKER", 1);
    fs::write(
        personal_skill_path(directory.path(), "paged").join("SKILL.md"),
        &changed,
    )
    .unwrap();
    let stale = read_skill_resource(
        &workspace,
        &skill.descriptor,
        None,
        next_offset,
        Some(&version),
    );
    assert!(matches!(
        stale,
        Err(ExtensionLoadError::SkillResource { ref reason, .. })
            if reason.contains("changed between pages")
                && reason.contains("offset 0")
                && reason.contains("omit read_version")
    ));

    let restarted = read_skill_resource(&workspace, &skill.descriptor, None, 0, None).unwrap();
    let restarted_version = restarted.read_version.clone();
    let mut changed_text = restarted.text.clone();
    let mut page = restarted;
    while let Some(offset) = page.next_offset {
        page = read_skill_resource(
            &workspace,
            &skill.descriptor,
            None,
            offset,
            Some(&restarted_version),
        )
        .unwrap();
        changed_text.push_str(&page.text);
    }
    assert_eq!(changed_text, changed);

    let shortened = "replacement resource is shorter than the old page offset";
    fs::write(
        personal_skill_path(directory.path(), "paged").join("SKILL.md"),
        shortened,
    )
    .unwrap();
    let truncated_stale = read_skill_resource(
        &workspace,
        &skill.descriptor,
        None,
        next_offset,
        Some(&version),
    );
    assert!(matches!(
        truncated_stale,
        Err(ExtensionLoadError::SkillResource { ref reason, .. })
            if reason.contains("resource changed between pages")
                && reason.contains("offset 0")
                && reason.contains("omit read_version")
    ));
    let shortened_restart =
        read_skill_resource(&workspace, &skill.descriptor, None, 0, None).unwrap();
    assert_eq!(shortened_restart.text, shortened);
    assert!(!shortened_restart.truncated);

    fs::write(
        personal_skill_path(directory.path(), "paged").join("SKILL.md"),
        &document,
    )
    .unwrap();

    let first_page = read_skill_resource(&workspace, &skill.descriptor, None, 0, None).unwrap();
    let version = first_page.read_version.clone();
    let mut full_text = first_page.text.clone();
    let mut page = first_page;
    while let Some(offset) = page.next_offset {
        page = read_skill_resource(&workspace, &skill.descriptor, None, offset, Some(&version))
            .unwrap();
        assert_eq!(page.offset, offset);
        assert_eq!(page.read_version, version);
        assert!(page.text.len() <= SKILL_RESOURCE_MAX_BYTES);
        if full_text.len() == SKILL_RESOURCE_MAX_BYTES - 1 {
            assert!(page.text.starts_with('🧪'));
        }
        full_text.push_str(&page.text);
    }
    assert!(
        full_text.ends_with(TAIL),
        "the final marker must be recovered"
    );
    assert_eq!(full_text, document);
}

#[test]
fn yaml_frontmatter_accepts_folded_quoted_text_and_portable_fields() {
    let directory = TestDirectory::new("skills-yaml");
    let text = concat!(
        "---\r\n",
        "name: quoted-skill\r\n",
        "description: >-\r\n",
        "  First folded line\r\n",
        "  and a \"quoted\" value\r\n",
        "license: MIT\r\n",
        "compatibility: rust\r\n",
        "metadata:\r\n",
        "  team: core\r\n",
        "allowed-tools:\r\n",
        "  - workspace.read\r\n",
        "---\r\n",
        "body\r\n",
    );
    write_skill(directory.path(), "quoted-skill", text);
    let workspace = workspace(directory.path());

    let loaded = load_workspace_skill(&workspace, "quoted-skill").unwrap();
    assert_eq!(
        loaded.descriptor.description,
        "First folded line and a \"quoted\" value"
    );
    assert_eq!(loaded.text, text);
}

#[test]
fn exact_load_reads_only_the_selected_document() {
    let directory = TestDirectory::new("skills-load");
    let selected = skill_document("selected", "selected workflow", "selected body\n");
    write_skill(directory.path(), "selected", &selected);
    write_skill(
        directory.path(),
        "other",
        "not a valid document and should not be loaded",
    );
    let resources = skill_path(directory.path(), "selected").join("resources");
    fs::create_dir_all(&resources).unwrap();
    let outside = TestDirectory::new("skills-resource-outside");
    fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    symlink(
        outside.path().join("secret.txt"),
        resources.join("secret.txt"),
    )
    .unwrap();
    let workspace = workspace(directory.path());

    let loaded = load_workspace_skill(&workspace, "selected").unwrap();
    assert_eq!(loaded.descriptor.name, "selected");
    assert_eq!(
        loaded.descriptor.path,
        path(".agents/skills/selected/SKILL.md")
    );
    assert_eq!(
        loaded.descriptor.local_path,
        directory.path().join(".agents/skills/selected/SKILL.md")
    );
    assert_eq!(loaded.text, selected);
}

#[test]
fn malformed_and_out_of_bounds_documents_are_reported_per_path() {
    let directory = TestDirectory::new("skills-invalid");
    write_skill(directory.path(), "malformed", "---\nname: malformed\n");
    write_skill(
        directory.path(),
        "wrong-name",
        skill_document("Wrong_Name", "description", "body"),
    );
    write_skill(
        directory.path(),
        "Bad_Name",
        skill_document("Bad_Name", "description", "body"),
    );
    write_skill(
        directory.path(),
        "empty-description",
        "---\nname: empty-description\ndescription: \n---\nbody",
    );
    write_skill(
        directory.path(),
        "long-description",
        format!(
            "---\nname: long-description\ndescription: {}\n---\nbody",
            "x".repeat(1025)
        ),
    );
    write_skill(
        directory.path(),
        "oversized",
        format!(
            "---\nname: oversized\ndescription: large\n---\n{}",
            "x".repeat(SKILL_INSTRUCTION_MAX_BYTES + 1)
        ),
    );
    let workspace = workspace(directory.path());

    let catalog = discover_workspace_skills(&workspace).unwrap();
    assert!(catalog.skills.is_empty());
    assert_eq!(catalog.issues.len(), 6);
    for name in [
        "malformed",
        "wrong-name",
        "Bad_Name",
        "empty-description",
        "long-description",
        "oversized",
    ] {
        assert!(
            catalog
                .issues
                .iter()
                .any(|issue| issue.contains(&format!(".agents/skills/{name}/SKILL.md")))
        );
    }

    assert!(matches!(
        load_workspace_skill(&workspace, "../escape"),
        Err(ExtensionLoadError::InvalidSkillName { .. })
    ));
}

#[test]
fn discovery_is_bounded_to_128_immediate_entries() {
    let directory = TestDirectory::new("skills-bound");
    for index in 0..129 {
        let name = format!("skill-{index:03}");
        write_skill(
            directory.path(),
            &name,
            skill_document(&name, "bounded workflow", "body"),
        );
    }
    let workspace = workspace(directory.path());

    let catalog = discover_workspace_skills(&workspace).unwrap();
    assert_eq!(catalog.skills.len(), 128);
    assert!(catalog.truncated);
    assert!(catalog.issues.is_empty());
}

#[test]
fn skill_symlinks_are_not_followed() {
    let directory = TestDirectory::new("skills-symlink");
    let outside = TestDirectory::new("skills-symlink-outside");
    fs::write(
        outside.path().join("SKILL.md"),
        skill_document("linked", "outside", "outside body"),
    )
    .unwrap();
    fs::create_dir_all(skill_path(directory.path(), "linked")).unwrap();
    symlink(
        outside.path().join("SKILL.md"),
        skill_path(directory.path(), "linked").join("SKILL.md"),
    )
    .unwrap();
    let workspace = workspace(directory.path());

    let catalog = discover_workspace_skills(&workspace).unwrap();
    assert!(catalog.skills.is_empty());
    assert_eq!(catalog.issues.len(), 1);
    assert!(catalog.issues[0].contains(".agents/skills/linked/SKILL.md"));
    assert!(matches!(
        load_workspace_skill(&workspace, "linked"),
        Err(ExtensionLoadError::Workspace(
            WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        ))
    ));
}

#[test]
fn skill_root_symlink_is_rejected() {
    let directory = TestDirectory::new("skills-root-symlink");
    let outside = TestDirectory::new("skills-root-symlink-outside");
    fs::create_dir_all(directory.path().join(".agents")).unwrap();
    symlink(outside.path(), directory.path().join(SKILLS_DIRECTORY)).unwrap();
    let workspace = workspace(directory.path());

    assert!(matches!(
        discover_workspace_skills(&workspace),
        Err(ExtensionLoadError::Workspace(
            WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        ))
    ));
}
