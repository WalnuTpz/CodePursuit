use crate::{
    PROVIDER_DEFINITIONS,
    terminal_text::{single_line_terminal_text, terminal_text},
};
use codepursuit_extensions::{SkillCatalog, SkillSource};
use serde_json::json;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
pub(super) struct Preset {
    pub origin: &'static str,
    pub base_path: &'static str,
    pub revision: &'static str,
    pub credential_env: &'static str,
}

struct Options {
    config: Option<PathBuf>,
    workspace: PathBuf,
    provider: Option<String>,
    model: Option<String>,
    permission_mode: Option<String>,
    instruction_policy: Option<&'static str>,
    access_days: u32,
}

pub(super) fn run(arguments: Vec<OsString>) -> ExitCode {
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(message) => return crate::usage_error(&message),
    };
    let stdin = io::stdin();
    let interactive = stdin.is_terminal() && io::stdout().is_terminal();
    match initialize(
        options,
        interactive,
        &mut stdin.lock(),
        &mut io::stdout().lock(),
        SystemTime::now,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("codepursuit: init: {}", terminal_text(&error.to_string()));
            match error.kind() {
                io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof => ExitCode::from(2),
                _ => ExitCode::from(3),
            }
        }
    }
}

fn parse(arguments: Vec<OsString>) -> Result<Options, String> {
    let mut arguments = arguments.into_iter();
    let mut config = None;
    let mut workspace = PathBuf::from(".");
    let mut provider = None;
    let mut model = None;
    let mut permission_mode = None;
    let mut instruction_policy = None;
    let mut access_days = 30;
    while let Some(argument) = arguments.next() {
        let key = argument.to_string_lossy();
        if !matches!(
            key.as_ref(),
            "--config"
                | "--workspace"
                | "--provider"
                | "--model"
                | "--permission-mode"
                | "--instruction-policy"
                | "--access-days"
        ) {
            return Err(format!("unknown init option {key}"));
        }
        let value = arguments
            .next()
            .ok_or_else(|| format!("{key} requires a value"))?;
        match key.as_ref() {
            "--config" => config = Some(PathBuf::from(value)),
            "--workspace" => workspace = PathBuf::from(value),
            "--provider" => {
                provider = Some(value.into_string().map_err(|_| "provider must be UTF-8")?)
            }
            "--model" => model = Some(value.into_string().map_err(|_| "model must be UTF-8")?),
            "--permission-mode" => {
                permission_mode = Some(
                    value
                        .into_string()
                        .map_err(|_| "permission mode must be UTF-8")?,
                )
            }
            "--instruction-policy" => {
                instruction_policy = Some(
                    value
                        .to_str()
                        .and_then(validate_instruction_policy)
                        .ok_or("--instruction-policy must be disabled, personal, agents, or agents_and_claude")?,
                );
            }
            "--access-days" => {
                access_days = value
                    .to_str()
                    .and_then(|value| value.parse().ok())
                    .filter(|days| *days != 0)
                    .ok_or("--access-days must be a positive integer")?;
            }
            _ => unreachable!("the option name was matched above"),
        }
    }
    Ok(Options {
        config,
        workspace,
        provider,
        model,
        permission_mode,
        instruction_policy,
        access_days,
    })
}

fn check_config_destination(path: &Path) -> io::Result<()> {
    let advice = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(metadata) if metadata.is_symlink() => {
            "is a symbolic link. Choose an unused path for init."
        }
        Ok(_) => "already exists. Use config set to edit it.",
    };
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} {advice}", path.display()),
    ))
}

fn initialize(
    options: Options,
    interactive: bool,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    clock: impl FnOnce() -> SystemTime,
) -> io::Result<()> {
    let explicit_config_path = options
        .config
        .as_deref()
        .map(std::path::absolute)
        .transpose()?;
    if let Some(path) = &explicit_config_path {
        check_config_destination(path)?;
    }
    let workspace = fs::canonicalize(&options.workspace)?;
    if !workspace.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Workspace must be a directory",
        ));
    }
    let (config_path, default_database_path) = match explicit_config_path {
        Some(config_path) => (config_path, None),
        None => {
            let paths = crate::default_config::paths_for_workspace(&workspace)?;
            check_config_destination(&paths.config_path)?;
            (paths.config_path, Some(paths.database_path))
        }
    };
    if let Some(data_directory) = default_database_path.as_deref().and_then(Path::parent)
        && crate::default_config::data_directory_has_entries(data_directory)?
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} already contains CodePursuit data but its config is missing; restore or use the original config instead of claiming this database",
                data_directory.display()
            ),
        ));
    }
    let provider = match options.provider {
        Some(provider) => provider,
        None if interactive => {
            writeln!(
                output,
                "Set up CodePursuit · no network requests or stored API keys"
            )?;
            let providers = PROVIDER_DEFINITIONS
                .iter()
                .filter(|provider| provider.setup.is_some())
                .map(|provider| provider.kind)
                .collect::<Vec<_>>()
                .join(" / ");
            writeln!(output, "Providers: {providers}")?;
            prompt(input, output, "Provider")?
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-terminal setup requires --provider and --model",
            ));
        }
    };
    let definition = PROVIDER_DEFINITIONS
        .iter()
        .find(|definition| definition.kind == provider)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown Provider; see codepursuit provider list",
            )
        })?;
    let preset = definition.setup.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "custom endpoints require explicit JSON configuration; see docs/configuration.md",
        )
    })?;
    let model = match options.model {
        Some(model) => model,
        None if interactive => prompt(input, output, "Model ID (from your Provider account)")?,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "setup requires --model",
            ));
        }
    };
    if model.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a model ID is required",
        ));
    }
    let permission_mode = match options.permission_mode {
        Some(mode) => validate_permission_mode(&mode).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--permission-mode must be ask, auto, or full",
            )
        })?,
        None if interactive => {
            writeln!(
                output,
                "Permission modes: ask (请求批准) / auto (帮我批准) / full (完全访问权限); Enter selects ask"
            )?;
            let mode = prompt(
                input,
                output,
                "Permission mode [ask/auto/full, Enter selects ask]",
            )?;
            if mode.trim().is_empty() {
                "ask"
            } else {
                validate_permission_mode(&mode).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "permission mode must be ask, auto, or full",
                    )
                })?
            }
        }
        None => "ask",
    };
    let now = clock()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let identity = format!("{:x}-{:x}", now.as_nanos(), std::process::id());
    let database = default_database_path.unwrap_or_else(|| {
        let mut path = config_path.as_os_str().to_os_string();
        path.push(".db");
        PathBuf::from(path)
    });
    let workspace_text = workspace.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Workspace path must be UTF-8 for JSON configuration",
        )
    })?;
    let database_text = database.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "config path must be UTF-8 for JSON configuration",
        )
    })?;
    let mut document = json!({
        "schema_version": codepursuit::PRODUCT_CONFIG_V2,
        "database_path": database_text,
        "workspace_root": workspace_text,
        "session_id": format!("session-{identity}"),
        "workspace_id": format!("workspace-{identity}"),
        "provider": {
            "kind": definition.kind,
            "origin": preset.origin,
            "base_path": preset.base_path,
            "destination_fingerprint": format!("{}{}", preset.origin, preset.base_path),
            "api_revision": preset.revision,
            "model": model,
            "transport_options_fingerprint": "default-v1",
            "credential_env": preset.credential_env,
        },
        "builtin_policy": "coding",
        "approval_policy": permission_mode,
        "instruction_policy": "disabled",
        "egress": {
            "expires_at_unix_ms": now.as_millis() as u64 + u64::from(options.access_days) * 86_400_000,
        },
    });
    if interactive || options.instruction_policy.is_some() {
        write_instruction_preview(
            output,
            &document,
            options.instruction_policy.unwrap_or("disabled"),
        )?;
    }
    let instruction_policy = match options.instruction_policy {
        Some(policy) => policy,
        None if interactive => {
            writeln!(output, "Choose rules and Skill metadata for new Sessions:")?;
            writeln!(
                output,
                "  disabled: decide later; no automatic rules or Skill metadata"
            )?;
            writeln!(output, "  personal: personal AGENTS.md and Skills")?;
            writeln!(
                output,
                "  agents: personal plus Workspace AGENTS.md and Skills"
            )?;
            writeln!(
                output,
                "  agents_and_claude: agents plus Workspace CLAUDE.md"
            )?;
            let policy = prompt(
                input,
                output,
                "Instruction policy [disabled/personal/agents/agents_and_claude, Enter selects disabled]",
            )?;
            if policy.is_empty() {
                "disabled"
            } else {
                validate_instruction_policy(&policy).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "instruction policy must be disabled, personal, agents, or agents_and_claude",
                    )
                })?
            }
        }
        None => "disabled",
    };
    document["instruction_policy"] = json!(instruction_policy);
    let mut text = serde_json::to_string_pretty(&document).expect("setup configuration is JSON");
    text.push('\n');
    codepursuit::create_config(&config_path, &text).map_err(|error| match error {
        codepursuit::ConfigFileError::Io(error) => error,
        error => io::Error::new(io::ErrorKind::InvalidInput, error),
    })?;
    writeln!(
        output,
        "Created {}",
        terminal_text(&config_path.display().to_string())
    )?;
    writeln!(output, "Session database: {}", terminal_text(database_text))?;
    writeln!(
        output,
        "Workspace: {}",
        terminal_text(&workspace.display().to_string())
    )?;
    writeln!(
        output,
        "Provider: {} · {}{}",
        definition.kind, preset.origin, preset.base_path
    )?;
    writeln!(output, "Model: {} (not verified)", terminal_text(&model))?;
    writeln!(
        output,
        "Coding enabled; permission mode: {}.",
        permission_mode_description(permission_mode)
    )?;
    writeln!(
        output,
        "Instruction policy: {instruction_policy} — {}.",
        crate::skills::automatic_loading_label(instruction_policy)
    )?;
    writeln!(
        output,
        "The policy is saved for new Sessions; rule loading occurs when a Session starts."
    )?;
    writeln!(
        output,
        "Provider access: {} days. Requests can send conversation and Workspace context and may incur charges.",
        options.access_days
    )?;
    writeln!(
        output,
        "No Provider request was sent. No credential was read or saved.\n"
    )?;
    writeln!(
        output,
        "Set the API key in Bash (hidden input; not recorded in shell history):"
    )?;
    writeln!(
        output,
        "  read -rsp 'Provider API key: ' {}; export {}",
        preset.credential_env, preset.credential_env
    )?;
    writeln!(output, "\nCheck the local setup, then start:")?;
    let selected_by_default = options.config.is_none()
        && crate::default_config::nearest_config().is_ok_and(|(path, _)| path == config_path);
    if selected_by_default {
        writeln!(output, "  codepursuit doctor")?;
        writeln!(output, "  codepursuit")
    } else {
        let config_argument = shell_path(&config_path)?;
        writeln!(output, "  codepursuit doctor --config {config_argument}")?;
        writeln!(output, "  codepursuit tui --config {config_argument}")
    }
}

fn validate_instruction_policy(policy: &str) -> Option<&'static str> {
    match policy.trim() {
        "disabled" => Some("disabled"),
        "personal" => Some("personal"),
        "agents" => Some("agents"),
        "agents_and_claude" => Some("agents_and_claude"),
        _ => None,
    }
}

fn write_instruction_preview(
    output: &mut dyn Write,
    document: &serde_json::Value,
    policy: &str,
) -> io::Result<()> {
    let mut preview = document.clone();
    preview["instruction_policy"] = json!("agents_and_claude");
    let config = codepursuit::ProductConfig::from_json(&preview.to_string())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    writeln!(output, "\nAvailable rule and Skill sources (preview):")?;
    if let Some(root) = config.personal_instruction_root() {
        writeln!(
            output,
            "  Personal: {} (all Workspaces); Skills: {}",
            single_line_terminal_text(&root.join("AGENTS.md").display().to_string()),
            single_line_terminal_text(&root.join("skills").display().to_string())
        )?;
    } else {
        writeln!(
            output,
            "  Personal: unavailable (no absolute XDG_CONFIG_HOME or HOME)"
        )?;
    }
    let workspace = config.workspace_root();
    writeln!(
        output,
        "  Workspace: {} and {} (root and descendants); Skills: {}",
        single_line_terminal_text(&workspace.join("AGENTS.md").display().to_string()),
        single_line_terminal_text(&workspace.join("CLAUDE.md").display().to_string()),
        single_line_terminal_text(&workspace.join(".agents/skills").display().to_string())
    )?;
    writeln!(
        output,
        "  Preview lists root rules and bounded Skill metadata. Nested rules load after reads and directory listings, and before managed edits."
    )?;
    writeln!(
        output,
        "  The policy selects sources, not tool or network permissions."
    )?;

    preview["instruction_policy"] = json!(policy);
    let rules = codepursuit::ProductConfig::from_json(&preview.to_string())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let status = rules.instruction_status();
    if policy == "disabled" {
        // Before opt-in, show candidate paths without opening their contents.
        for path in config
            .personal_instruction_root()
            .map(|root| root.join("AGENTS.md"))
            .into_iter()
            .chain([workspace.join("AGENTS.md"), workspace.join("CLAUDE.md")])
        {
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => writeln!(
                    output,
                    "  Rule available: {} (contents not read)",
                    single_line_terminal_text(&path.display().to_string())
                )?,
                Ok(_) => writeln!(
                    output,
                    "  Rule issue: {} is not a regular file",
                    single_line_terminal_text(&path.display().to_string())
                )?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => writeln!(
                    output,
                    "  Rule issue: {} — {error}",
                    single_line_terminal_text(&path.display().to_string())
                )?,
            }
        }
    } else if status.sources.is_empty() {
        writeln!(output, "  No enabled root rules found.")?;
    }
    let mut rule_issue = false;
    for source in &status.sources {
        let path = single_line_terminal_text(&source.local_path.display().to_string());
        if let Some(issue) = &source.issue {
            rule_issue = true;
            writeln!(
                output,
                "  Rule issue: {path} — {}",
                single_line_terminal_text(issue)
            )?;
        } else {
            writeln!(
                output,
                "  Rule available: {path} ({})",
                single_line_terminal_text(source.scope)
            )?;
        }
    }
    if rule_issue {
        writeln!(
            output,
            "  Repair an affected rule before use: if its source is enabled, loading it in the first Session will fail with the original error."
        )?;
    }

    preview["instruction_policy"] = json!("personal");
    let personal = codepursuit::ProductConfig::from_json(&preview.to_string())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    writeln!(output, "  Personal Skills available under personal:")?;
    write_preview_catalog(output, personal.discover_skills(), "personal")?;
    writeln!(
        output,
        "  Project-first Skills available under agents / agents_and_claude (also for explicit /skill under disabled):"
    )?;
    writeln!(
        output,
        "  A project Skill takes priority over a same-name personal Skill; a broken project entry blocks fallback."
    )?;
    write_preview_catalog(output, config.discover_skills(), "agents_and_claude")
}

fn write_preview_catalog(
    output: &mut dyn Write,
    result: Result<SkillCatalog, codepursuit_extensions::ExtensionLoadError>,
    policy: &str,
) -> io::Result<()> {
    let catalog = match result {
        Ok(catalog) => catalog,
        Err(error) => {
            return writeln!(
                output,
                "    Discovery issue: {}",
                single_line_terminal_text(&error.to_string())
            );
        }
    };
    if catalog.skills.is_empty() {
        writeln!(output, "    none discovered")?;
    }
    for skill in &catalog.skills {
        let source = match skill.source {
            SkillSource::Personal => "personal",
            SkillSource::Workspace => "Workspace",
        };
        write!(
            output,
            "    {} — {source}: {}",
            single_line_terminal_text(&skill.name),
            single_line_terminal_text(&skill.local_path.display().to_string())
        )?;
        if skill.disable_model_invocation {
            write!(
                output,
                " — {}",
                crate::skills::manual_only_status(
                    policy,
                    &skill.source,
                    skill.invocation_note.as_deref()
                )
            )?;
        }
        writeln!(output)?;
    }
    for issue in &catalog.issues {
        writeln!(
            output,
            "    Discovery issue: {}",
            single_line_terminal_text(issue)
        )?;
    }
    for name in &catalog.shadowed_names {
        writeln!(
            output,
            "    {}: invalid project entry; any same-name personal Skill is hidden",
            single_line_terminal_text(name)
        )?;
    }
    if catalog.truncated {
        writeln!(
            output,
            "    Catalog truncated at the bounded discovery limit."
        )?;
    }
    Ok(())
}

fn validate_permission_mode(mode: &str) -> Option<&'static str> {
    match mode.trim() {
        "ask" => Some("ask"),
        "auto" => Some("auto"),
        "full" => Some("full"),
        _ => None,
    }
}

fn permission_mode_description(mode: &str) -> &'static str {
    match mode {
        "auto" => {
            "auto — Workspace reads, managed edits and offline checks run automatically. Eligible Host and web requests get a separate review"
        }
        "full" => {
            "full — authorized intents run without prompting; default processes use Guarded Host"
        }
        _ => {
            "ask — Workspace reads, managed edits and offline checks run automatically. Other authorized requests require your approval"
        }
    }
}

fn prompt(input: &mut dyn BufRead, output: &mut dyn Write, label: &str) -> io::Result<String> {
    write!(output, "{label} > ")?;
    output.flush()?;
    let mut line = String::new();
    if input.take(1025).read_line(&mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "setup cancelled before saving",
        ));
    }
    if line.len() > 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "setup response exceeds 1024 bytes",
        ));
    }
    Ok(line.trim().to_owned())
}

fn shell_path(path: &Path) -> io::Result<String> {
    let path = path.to_string_lossy();
    let quoted = shlex::try_quote(&path).map_err(io::Error::other)?;
    Ok(terminal_text(&quoted).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn explicit_seven_day_lifetime_uses_the_initialization_time() {
        let directory = tempfile::tempdir().unwrap();
        let fixed_time = UNIX_EPOCH + Duration::new(1_700_000_000, 987_654_321);
        for provider in PROVIDER_DEFINITIONS.iter().filter(|p| p.setup.is_some()) {
            let config_path = directory.path().join(format!("{}.json", provider.kind));
            let options = parse(vec![
                "--config".into(),
                config_path.as_os_str().into(),
                "--workspace".into(),
                directory.path().as_os_str().into(),
                "--provider".into(),
                provider.kind.into(),
                "--model".into(),
                "account-model".into(),
                "--access-days".into(),
                "7".into(),
            ])
            .unwrap();
            initialize(options, false, &mut io::empty(), &mut io::sink(), || {
                fixed_time
            })
            .unwrap();

            let text = fs::read_to_string(config_path).unwrap();
            let config = codepursuit::ProductConfig::from_json(&text).unwrap();
            assert_eq!(
                config
                    .invocation_disclosure()
                    .provider_egress
                    .expires_at_unix_ms,
                1_700_604_800_987,
                "{}",
                provider.kind
            );
        }
    }
}
