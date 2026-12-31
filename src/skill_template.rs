use crate::SessionRuntime;
use crate::terminal_text::single_line_terminal_text;
use codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES;
use codepursuit_extensions::SkillDescriptor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TemplateCommand<'a> {
    pub preview_only: bool,
    pub name: &'a str,
    pub arguments: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedTemplate {
    pub input: String,
    pub source: String,
    pub origin: &'static str,
    pub preview_only: bool,
    pub settings: String,
    pub tools: String,
}

impl PreparedTemplate {
    pub fn context(&self) -> String {
        format!("Template source: {}\n{}", self.source, self.settings)
    }

    pub fn preview(&self) -> String {
        format!(
            "Draft unchanged. Omit --preview to prepare a new draft.\n{}\n\n{}\n\n{}",
            self.context(),
            self.input,
            self.tools
        )
    }
}

pub(crate) fn command(input: &str) -> Option<Result<TemplateCommand<'_>, String>> {
    let input = input.trim_start();
    let rest = input.strip_prefix("/template")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }

    let rest = rest.trim_start();
    let preview_only = rest.split_whitespace().next() == Some("--preview");
    let rest = if preview_only {
        rest["--preview".len()..].trim_start()
    } else {
        rest
    };
    if rest.is_empty() {
        return Some(Err("use /template [--preview] NAME [ARGUMENTS]".to_owned()));
    }
    let (name, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    Some(Ok(TemplateCommand {
        preview_only,
        name,
        arguments,
    }))
}

pub(crate) fn prepare(
    runtime: &SessionRuntime,
    command: TemplateCommand<'_>,
) -> Result<PreparedTemplate, String> {
    let skill = runtime
        .load_skill(command.name)
        .map_err(|error| format!("cannot prepare Skill template {:?}: {error}", command.name))?;
    let descriptor = &skill.descriptor;
    let label = crate::skills::skill_source_label(&descriptor.source);
    let source = format!(
        "{label}: {}",
        single_line_terminal_text(&descriptor.local_path.display().to_string())
    );
    let prefix = format!(
        "Skill template: {} ({label}: {})\n\n",
        descriptor.name,
        descriptor.path.as_str()
    );
    let prefix_len = prefix.len();
    let input = expand(prefix, skill_body(&skill.text), command.arguments)?;
    if input[prefix_len..].trim().is_empty() {
        return Err(format!(
            "Skill template {:?} has an empty body after expansion",
            descriptor.name
        ));
    }
    let settings = preview_settings(runtime, descriptor);
    let tools = crate::product::session_tool_directory(runtime, runtime.collaboration_mode())
        .map_err(|error| format!("cannot preview Session tools: {error}"))?;
    let mut names = tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();
    names.sort_unstable();
    Ok(PreparedTemplate {
        input,
        source,
        origin: if descriptor.shadowed_personal_path.is_some() {
            "Workspace over Personal"
        } else {
            label
        },
        preview_only: command.preview_only,
        settings,
        tools: format!(
            "Session tools ({}). Calls still require permission.\n{}",
            names.len(),
            names.join(", ")
        ),
    })
}

fn preview_settings(runtime: &SessionRuntime, skill: &SkillDescriptor) -> String {
    let session = runtime.current_descriptor();
    let mut lines = vec![
        format!(
            "Session model: {} · effort: {}",
            single_line_terminal_text(session.provider_target().model().as_str()),
            session.reasoning_effort().unwrap_or("default")
        ),
        format!(
            "Mode: {} · Built-ins: {:?} · Approval: {}",
            crate::product::collaboration_mode_name(runtime.collaboration_mode()),
            runtime.builtin_tool_policy(),
            crate::product::approval_policy_name(runtime.permission_mode())
        ),
    ];
    if let Some(path) = &skill.shadowed_personal_path {
        lines.push(format!(
            "Workspace takes precedence over Personal ({})",
            single_line_terminal_text(&path.display().to_string())
        ));
    }
    let policy = runtime.instruction_policy().as_str();
    let automatic = if skill.disable_model_invocation {
        crate::skills::manual_only_status(policy, &skill.source, skill.invocation_note.as_deref())
    } else if crate::skills::automatic_skill_enabled(policy, &skill.source, false) {
        "enabled".to_owned()
    } else {
        "disabled by instruction_policy".to_owned()
    };
    lines.push(format!(
        "Automatic Skill invocation ({policy}): {automatic}"
    ));
    if let Some(role) = &skill.coding {
        lines.push(format!(
            "Coding role inactive for /template: {}",
            crate::skills::coding_role_label(role)
        ));
    }
    lines.push(
        "Only the draft text is added. Skill access and permissions stay unchanged.".to_owned(),
    );
    lines.join("\n")
}

// load_skill has already validated the frontmatter, including these line boundaries.
fn skill_body(text: &str) -> &str {
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        offset += line.len();
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if index > 0 && line == "---" {
            return &text[offset..];
        }
    }
    unreachable!("loaded Skill frontmatter has a closing delimiter")
}

fn expand(mut output: String, mut body: &str, arguments: &str) -> Result<String, String> {
    let mut words: Option<Vec<String>> = None;
    while let Some(dollar) = body.find('$') {
        append(&mut output, &body[..dollar])?;
        body = &body[dollar + 1..];
        if let Some(rest) = body.strip_prefix('$') {
            append(&mut output, "$")?;
            body = rest;
            continue;
        }
        if let Some(rest) = body.strip_prefix("ARGUMENTS")
            && !rest
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            append(&mut output, arguments)?;
            body = rest;
            continue;
        }
        if let Some(index @ b'1'..=b'9') = body.as_bytes().first().copied()
            && !body.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        {
            if words.is_none() {
                words = Some(split_arguments(arguments)?);
            }
            let position = usize::from(index - b'1');
            let value = words
                .as_ref()
                .and_then(|words| words.get(position))
                .ok_or_else(|| format!("Skill template requires argument ${}", index as char))?;
            append(&mut output, value)?;
            body = &body[1..];
            continue;
        }
        append(&mut output, "$")?;
    }
    append(&mut output, body)?;
    Ok(output)
}

fn split_arguments(arguments: &str) -> Result<Vec<String>, String> {
    shlex::split(arguments).ok_or_else(|| {
        "Skill template arguments have an unclosed quote or trailing escape".to_owned()
    })
}

fn append(output: &mut String, text: &str) -> Result<(), String> {
    if text.len() > MAX_CONTEXT_FRAGMENT_BYTES.saturating_sub(output.len()) {
        return Err(format!(
            "expanded Skill template exceeds {MAX_CONTEXT_FRAGMENT_BYTES} UTF-8 bytes"
        ));
    }
    output.push_str(text);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_platform::ManagedWorkspace;
    use codepursuit_protocol::WorkspaceId;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, SessionRuntime) {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let runtime = SessionRuntime::create(
            directory.path().join("runtime.db"),
            &workspace,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
            crate::WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        (directory, runtime)
    }

    fn write_skill(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!(
                "---\nname: shared\ndescription: Example template\ndisable-model-invocation: true\n---\n{body}"
            ),
        )
        .unwrap();
    }

    fn project_skill(directory: &tempfile::TempDir) -> PathBuf {
        directory
            .path()
            .join("workspace/.agents/skills/shared/SKILL.md")
    }

    fn request(runtime: &SessionRuntime, arguments: &str) -> Result<PreparedTemplate, String> {
        let input = format!("/template shared {arguments}");
        prepare(runtime, command(&input).unwrap().unwrap())
    }

    #[test]
    fn command_recognizes_only_template_and_preserves_raw_arguments() {
        assert_eq!(command("/templates shared"), None);
        assert_eq!(command("other /template shared"), None);
        assert!(command("/template  ").unwrap().is_err());
        assert!(command("/template --preview  ").unwrap().is_err());
        assert_eq!(
            command("/template --preview  shared  --preview").unwrap(),
            Ok(TemplateCommand {
                preview_only: true,
                name: "shared",
                arguments: " --preview",
            })
        );
        assert_eq!(
            command("  /template\tshared  α  \"two words\"  ").unwrap(),
            Ok(TemplateCommand {
                preview_only: false,
                name: "shared",
                arguments: " α  \"two words\"  ",
            })
        );
        assert_eq!(
            command("/template shared").unwrap(),
            Ok(TemplateCommand {
                preview_only: false,
                name: "shared",
                arguments: "",
            })
        );
    }

    #[test]
    fn positions_use_quoted_unicode_words_without_reexpanding_inserted_values() {
        let (directory, runtime) = fixture();
        write_skill(
            &project_skill(&directory),
            "first=$1\nsecond=$2\nthird=$3\nfourth=$4\nraw=$ARGUMENTS\nescape=$$1 $$ARGUMENTS\nunknown=$NAME $10 $ARGUMENTS_more\n",
        );
        let arguments = "'你好 世界' \"two \\\"quoted\\\" words\" '$2' \"#42\"";
        let prepared = request(&runtime, arguments).unwrap();
        assert_eq!(
            prepared.input,
            format!(
                "Skill template: shared (Workspace: .agents/skills/shared/SKILL.md)\n\nfirst=你好 世界\nsecond=two \"quoted\" words\nthird=$2\nfourth=#42\nraw={arguments}\nescape=$1 $ARGUMENTS\nunknown=$NAME $10 $ARGUMENTS_more\n"
            )
        );
    }

    #[test]
    fn literal_command_shapes_and_unmatched_quotes_remain_ordinary_text() {
        let (directory, runtime) = fixture();
        let path = project_skill(&directory);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            "---\r\nname: shared\r\ndescription: Example\r\n---\r\n!touch marker\r\n/exit\r\n$ARGUMENTS\r\n$$1 $10",
        )
        .unwrap();
        let arguments = "'unclosed $(touch marker)";
        let prepared = request(&runtime, arguments).unwrap();
        assert_eq!(
            prepared.input,
            format!(
                "Skill template: shared (Workspace: .agents/skills/shared/SKILL.md)\n\n!touch marker\r\n/exit\r\n{arguments}\r\n$1 $10"
            )
        );
        assert!(!directory.path().join("workspace/marker").exists());
    }

    #[test]
    fn selects_the_actual_source_and_prepared_text_is_a_snapshot() {
        let (directory, mut runtime) = fixture();
        let project = project_skill(&directory);
        let personal_root = directory.path().join("personal");
        let personal = personal_root.join("skills/shared/SKILL.md");
        write_skill(&project, "project $ARGUMENTS");
        write_skill(&personal, "personal $ARGUMENTS");
        let personal_workspace = ManagedWorkspace::open(
            &personal_root,
            WorkspaceId::new("skill-template-personal").unwrap(),
        )
        .unwrap();
        runtime
            .attach_personal_sources(
                Some(personal_root),
                Some(Arc::new(personal_workspace)),
                None,
            )
            .unwrap();

        let prepared = request(&runtime, "original").unwrap();
        assert!(prepared.input.ends_with("project original"));
        assert_eq!(prepared.source, format!("Workspace: {}", project.display()));
        let preview = prepared.preview();
        assert!(preview.contains(&format!(
            "Workspace takes precedence over Personal ({})",
            personal.display()
        )));
        assert!(!preview.contains("personal original"));
        assert!(!prepared.input.contains(&personal.display().to_string()));
        write_skill(&project, "changed $ARGUMENTS");
        assert!(
            request(&runtime, "later")
                .unwrap()
                .input
                .ends_with("changed later")
        );
        fs::remove_file(&project).unwrap();
        assert!(prepared.input.ends_with("project original"));
        assert!(request(&runtime, "later").is_err());
        fs::remove_dir_all(project.parent().unwrap()).unwrap();
        let personal_prepared = request(&runtime, "selected").unwrap();
        assert!(
            personal_prepared
                .input
                .starts_with("Skill template: shared (Personal: skills/shared/SKILL.md)\n\n")
        );
        assert!(personal_prepared.input.ends_with("personal selected"));
        assert_eq!(
            personal_prepared.source,
            format!("Personal: {}", personal.display())
        );
    }

    #[test]
    fn preview_uses_current_session_tools_and_keeps_role_and_limits_out_of_the_draft() {
        let (directory, mut runtime) = fixture();
        let path = project_skill(&directory);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "---\nname: shared\ndescription: Review\nallowed-tools: Bash\ncoding: {model: child-only}\n---\nCheck $1").unwrap();
        let command = command("/template --preview shared src").unwrap().unwrap();
        let prepared = prepare(&runtime, command).unwrap();
        assert!(prepared.preview_only);
        let preview = prepared.preview();
        for value in [
            "Session model: YOUR_MODEL_ID",
            "Approval: deny",
            "manual-only",
            "allowed-tools",
            "child-only",
            "workspace.read",
            "skill.read",
        ] {
            assert!(preview.contains(value), "{value} missing from {preview}");
            assert!(!prepared.input.contains(value));
        }
        assert!(!prepared.tools.contains("process.run"));
        runtime
            .set_collaboration_mode(codepursuit_storage::SessionCollaborationMode::Plan, None)
            .unwrap();
        let plan = prepare(&runtime, command).unwrap();
        assert!(plan.settings.contains("Mode: plan"));
        assert!(!plan.tools.contains("skill.read"));
        assert!(plan.tools.contains("workspace.read"));
        assert_eq!(plan.input, prepared.input);
    }

    #[test]
    fn limit_counts_the_prefix_and_expanded_utf8_bytes() {
        let (directory, runtime) = fixture();
        write_skill(&project_skill(&directory), "$ARGUMENTS");
        let prefix = "Skill template: shared (Workspace: .agents/skills/shared/SKILL.md)\n\n";
        let available = MAX_CONTEXT_FRAGMENT_BYTES - prefix.len();
        let mut arguments = "文".repeat(available / "文".len());
        arguments.push_str(&"x".repeat(available % "文".len()));
        let prepared = request(&runtime, &arguments).unwrap();
        assert_eq!(prepared.input.len(), MAX_CONTEXT_FRAGMENT_BYTES);
        assert!(prepared.input.ends_with(&arguments));
        let error = request(&runtime, &format!("{arguments}é")).unwrap_err();
        assert!(error.contains("65536 UTF-8 bytes"), "{error}");
    }

    #[test]
    fn reports_missing_positions_quotes_and_empty_expansion() {
        let (directory, runtime) = fixture();
        let path = project_skill(&directory);
        write_skill(&path, "$2");
        assert!(request(&runtime, "one").unwrap_err().contains("$2"));
        assert!(request(&runtime, "one #two").unwrap_err().contains("$2"));
        write_skill(&path, "$1");
        assert!(request(&runtime, "'one").unwrap_err().contains("quote"));
        assert!(request(&runtime, "one\\").unwrap_err().contains("escape"));
        write_skill(&path, "$ARGUMENTS");
        assert!(request(&runtime, "  ").unwrap_err().contains("empty body"));
        write_skill(&path, "\n\t");
        assert!(
            request(&runtime, "unused")
                .unwrap_err()
                .contains("empty body")
        );
        let error = prepare(
            &runtime,
            TemplateCommand {
                preview_only: false,
                name: "missing",
                arguments: "",
            },
        )
        .unwrap_err();
        assert!(error.contains("missing"), "{error}");
    }
}
