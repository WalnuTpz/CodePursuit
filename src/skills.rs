use crate::InstructionStatus;
use codepursuit_extensions::{CodingRoleEffort, CodingRolePreferences, SkillCatalog, SkillSource};
use std::io::{self, Write};

/// Writes the bounded Skills catalog in the same human-facing shape used by
/// the standalone command and the interactive line command. Keep diagnostics
/// alongside entries: partially readable Skill roots are still useful.
pub(crate) fn write_catalog(
    output: &mut dyn Write,
    catalog: &SkillCatalog,
    policy: &str,
) -> io::Result<()> {
    writeln!(output, "Skills (instruction_policy={policy}):")?;
    writeln!(output, "  resolution: {}", skill_resolution_label(policy))?;
    writeln!(
        output,
        "  automatic loading: {}",
        automatic_loading_label(policy)
    )?;
    if catalog.skills.is_empty() {
        writeln!(output, "  none discovered")?;
    } else {
        for skill in &catalog.skills {
            writeln!(
                output,
                "  {} — {}",
                crate::terminal_text::terminal_text(&skill.name),
                crate::terminal_text::terminal_text(&skill.description),
            )?;
            writeln!(
                output,
                "    source: {} ({})",
                skill_source_label(&skill.source),
                crate::terminal_text::terminal_text(&skill.local_path.display().to_string()),
            )?;
            writeln!(
                output,
                "    automatic: {}",
                if automatic_skill_enabled(policy, &skill.source, skill.disable_model_invocation) {
                    "enabled".to_owned()
                } else if skill.disable_model_invocation {
                    manual_only_status(policy, &skill.source, skill.invocation_note.as_deref())
                } else {
                    "disabled by instruction_policy".to_owned()
                },
            )?;
            if let Some(path) = &skill.shadowed_personal_path {
                writeln!(
                    output,
                    "    Workspace takes precedence over Personal ({})",
                    crate::terminal_text::single_line_terminal_text(&path.display().to_string()),
                )?;
            }
            if let Some(coding) = &skill.coding {
                writeln!(output, "    coding role: {}", coding_role_label(coding))?;
            }
            writeln!(
                output,
                "    relative path: {}",
                crate::terminal_text::terminal_text(skill.path.as_str()),
            )?;
        }
    }
    if catalog.truncated {
        writeln!(
            output,
            "Catalog truncated: the configured Skill roots contain more entries than the bounded listing."
        )?;
    }
    if !catalog.issues.is_empty() {
        writeln!(output, "Catalog issues:")?;
        for issue in &catalog.issues {
            writeln!(output, "  - {}", crate::terminal_text::terminal_text(issue),)?;
        }
    }
    if !catalog.shadowed_names.is_empty() {
        writeln!(
            output,
            "Invalid Workspace definitions (same-name Personal fallback is blocked):"
        )?;
        for name in &catalog.shadowed_names {
            writeln!(
                output,
                "  - {}: invalid Workspace Skill definition",
                crate::terminal_text::terminal_text(name),
            )?;
        }
    }
    writeln!(
        output,
        "Usage: /skill NAME TASK  (select a Skill, then provide the task to run)"
    )?;
    writeln!(
        output,
        "       /template NAME [ARGUMENTS]  (prepare an editable task draft from the Skill body)"
    )?;
    writeln!(
        output,
        "       /coding-role NAME TASK  (select a Skill's coding preferences for a new coding child)"
    )?;
    Ok(())
}

pub(crate) fn coding_role_label(coding: &CodingRolePreferences) -> String {
    let model = coding.model.as_deref().map_or_else(
        || "inherit".to_owned(),
        |model| format!("exact ({})", crate::terminal_text::terminal_text(model)),
    );
    let effort = match &coding.effort {
        CodingRoleEffort::Inherit => "inherit".to_owned(),
        CodingRoleEffort::Default => "default (null; omit native effort)".to_owned(),
        CodingRoleEffort::Exact(effort) => format!("exact ({effort})"),
    };
    format!("model={model}; effort={effort}")
}

pub(crate) fn instruction_status_lines(status: &InstructionStatus) -> Vec<String> {
    let mut lines = vec![format!(
        "Automatic rules and Skill metadata: {} ({})",
        automatic_loading_label(status.policy),
        status.policy
    )];
    lines.push(
        "Rule order: Personal baseline, Workspace root refinement, then deeper rules within their subtree."
            .to_owned(),
    );
    if status.sources.is_empty() {
        lines.push("No instruction files discovered.".to_owned());
    } else {
        for source in &status.sources {
            let excluded_reason = source.excluded_reason();
            let enabled = if let Some(reason) = excluded_reason {
                reason
            } else if source.enabled {
                "automatic loading permitted by policy"
            } else {
                "automatic loading disabled by policy"
            };
            lines.push(format!(
                "Rule source: {} · scope {} · {} · {}",
                instruction_source_label(&source.model_source),
                crate::terminal_text::terminal_text(source.scope),
                enabled,
                crate::terminal_text::terminal_text(&source.local_path.display().to_string()),
            ));
            if let Some(issue) = &source.issue
                && excluded_reason.is_none()
            {
                lines.push(format!(
                    "Rule discovery issue: {}",
                    crate::terminal_text::terminal_text(issue)
                ));
            }
        }
    }
    lines
}

fn instruction_source_label(source: &str) -> String {
    match source.strip_prefix("personal:") {
        Some(path) => format!("Personal {path}"),
        None => format!("Workspace {source}"),
    }
}

pub(crate) fn automatic_loading_label(policy: &str) -> &'static str {
    match policy {
        "disabled" => "off; explicit listing, /skill, /template, and /coding-role remain available",
        "personal" => "Personal rules and Skills only",
        "agents" => "Personal plus Workspace rules and Skills",
        "agents_and_claude" => "Personal and Workspace rules, Skills, and project CLAUDE.md",
        _ => "unknown policy",
    }
}

pub(crate) fn automatic_skill_enabled(
    policy: &str,
    source: &SkillSource,
    disable_model_invocation: bool,
) -> bool {
    !disable_model_invocation
        && match policy {
            "disabled" => false,
            "personal" => matches!(source, SkillSource::Personal),
            "agents" | "agents_and_claude" => true,
            _ => false,
        }
}

pub(crate) fn manual_only_status(policy: &str, source: &SkillSource, note: Option<&str>) -> String {
    match note {
        Some(note) => format!(
            "manual-only ({})",
            crate::terminal_text::single_line_terminal_text(note)
        ),
        None => manual_only_label(policy, source).to_owned(),
    }
}

pub(crate) fn manual_only_label(policy: &str, source: &SkillSource) -> &'static str {
    if automatic_skill_enabled(policy, source, false) {
        "manual-only (disable-model-invocation); explicit use is available"
    } else {
        "manual-only (disable-model-invocation); off under the current policy"
    }
}

pub(crate) fn skill_source_label(source: &SkillSource) -> &'static str {
    match source {
        SkillSource::Personal => "Personal",
        SkillSource::Workspace => "Workspace",
    }
}

pub(crate) fn skill_resolution_label(policy: &str) -> &'static str {
    match policy {
        "personal" => "Personal Skills only under this policy",
        "disabled" => "explicit lookup spans both sources; Workspace Skills take priority",
        "agents" | "agents_and_claude" => "Workspace Skills take priority over Personal Skills",
        _ => "unknown source policy",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_platform::ManagedWorkspace;
    use codepursuit_protocol::WorkspaceId;
    use std::fs;

    #[test]
    fn automatic_availability_combines_source_policy_with_manual_only() {
        for (policy, source, policy_enabled) in [
            ("disabled", SkillSource::Personal, false),
            ("disabled", SkillSource::Workspace, false),
            ("personal", SkillSource::Personal, true),
            ("personal", SkillSource::Workspace, false),
            ("agents", SkillSource::Personal, true),
            ("agents", SkillSource::Workspace, true),
            ("agents_and_claude", SkillSource::Workspace, true),
        ] {
            assert_eq!(
                automatic_skill_enabled(policy, &source, false),
                policy_enabled
            );
            assert!(!automatic_skill_enabled(policy, &source, true));
        }
    }

    #[test]
    fn excluded_instruction_is_not_reported_as_a_discovery_failure() {
        let directory = tempfile::tempdir().unwrap();
        let config = serde_json::json!({
            "schema_version": 2,
            "database_path": directory.path().join("runtime.db"),
            "workspace_root": directory.path(),
            "session_id": "instruction-status-test",
            "workspace_id": "instruction-status-test",
            "provider": {
                "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "fixture", "api_revision": "fixture",
                "model": "fixture", "transport_options_fingerprint": "fixture",
                "api_surface": "chat_completions"
            },
            "builtin_policy": "read_only", "approval_policy": "deny",
            "instruction_policy": "agents",
            "instruction_exclusions": [
                {"source": "personal", "path": "AGENTS.md"},
                {"source": "workspace", "path": "vendor/AGENTS.md"}
            ],
            "egress": {"expires_at_unix_ms": u64::MAX}
        });
        let status = crate::ProductConfig::from_json(&config.to_string())
            .unwrap()
            .instruction_status();
        let lines = instruction_status_lines(&status).join("\n");
        assert!(lines.contains("Workspace vendor/AGENTS.md"));
        assert!(lines.contains("excluded by instruction_exclusions"));
        assert!(!lines.contains("Rule discovery issue"));
    }

    #[test]
    fn catalog_displays_coding_role_preferences_and_usage() {
        let directory = tempfile::tempdir().unwrap();
        for (name, coding) in [
            ("inherit", "coding: {}"),
            ("omitted", "coding: {model: code-model, effort: null}"),
            ("exact", "coding: {effort: default}"),
        ] {
            let path = directory
                .path()
                .join(format!(".agents/skills/{name}/SKILL.md"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                path,
                format!("---\nname: {name}\ndescription: Example.\n{coding}\n---\nbody\n"),
            )
            .unwrap();
        }
        let workspace = ManagedWorkspace::open(
            directory.path(),
            WorkspaceId::new("coding-role-catalog").unwrap(),
        )
        .unwrap();
        let catalog = codepursuit_extensions::discover_workspace_skills(&workspace).unwrap();
        let mut output = Vec::new();
        write_catalog(&mut output, &catalog, "agents").unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("source: Workspace"));
        assert!(output.contains("coding role: model=inherit; effort=inherit"));
        assert!(output.contains(
            "coding role: model=exact (code-model); effort=default (null; omit native effort)"
        ));
        assert!(output.contains("coding role: model=inherit; effort=exact (default)"));
        assert!(output.contains("/coding-role NAME TASK"));
    }
}
