use codepursuit::{
    BuiltinToolPolicy, ProductConfig, SessionApproval, SessionRuntime, WorkspaceInstructionPolicy,
};
use codepursuit_core::{
    AccountProfileIdentity, AuthorizationDecision, EffectRecovery, JournalCommit, PlannedEffect,
    ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderTargetV1, ProviderTransportOptionsFingerprint, ReducerAction, ReducerCommand,
    SemanticLedgerEntry, ToolIntent, ToolPrincipal, ToolPrincipalKind, ToolProposal,
    TurnInputSource, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CommandId, EffectId, ModelAttemptId, SessionId, ToolCallId,
    TurnId, WorkspaceId,
};
use codepursuit_storage::{SessionCollaborationMode, SessionDescriptor, SqliteRuntimeJournal};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

fn codepursuit() -> Command {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
}

#[test]
fn feedback_works_without_a_session_and_keeps_report_details_off_the_command_line() {
    let directory = TestDirectory::new();
    let outside = directory.path().join("private-project");
    std::fs::create_dir(&outside).unwrap();
    let run = |args: &[&str], lang: &str| {
        codepursuit()
            .current_dir(&outside)
            .env_clear()
            .env("HOME", &outside)
            .env("CODEPURSUIT_UI_LANGUAGE", lang)
            .env("OPENAI_API_KEY", "fixture-not-for-reports")
            .args(args)
            .output()
            .unwrap()
    };
    let version = String::from_utf8(run(&["--version"], "en").stdout).unwrap();
    for (args, lang, required) in [
        (&["feedback"][..], "en", "error code and exit status"),
        (&["feedback", "--private"], "en", "Do not post in an issue"),
        (&["feedback"], "zh", "空项目"),
        (&["feedback", "--private"], "zh", "请勿发到问题区"),
    ] {
        let result = run(args, lang);
        assert!(result.status.success() && result.stderr.is_empty());
        let draft = String::from_utf8(result.stdout).unwrap();
        assert!(draft.contains(&version) && draft.contains(required));
        assert!(!draft.contains("private-project") && !draft.contains("fixture-not-for-reports"));
    }
    let rejected = run(&["feedback", "--private", "sensitive-details"], "en");
    assert_eq!(rejected.status.code(), Some(2));
    assert!(rejected.stdout.is_empty());
    assert!(
        !String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("sensitive-details")
    );
    assert_eq!(outside.read_dir().unwrap().count(), 0);
}

fn codepursuit_with_test_xdg(home: &Path, config_home: &Path, data_home: &Path) -> Command {
    let mut command = codepursuit();
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_DATA_HOME", data_home);
    command
}

#[test]
fn skills_commands_read_project_documents_without_credentials_or_a_session() {
    let directory = TestDirectory::new();
    let config = directory.path().join("config.json");
    let database = directory.path().join("not-created.db");
    write_config(
        &config,
        &database,
        &SessionId::new("skill-list-session").unwrap(),
    );
    let skill_dir = directory.path().join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    const SKILL: &str =
        "---\nname: review\ndescription: Review the current code.\n---\nRead first, then report.\n";
    std::fs::write(skill_dir.join("SKILL.md"), SKILL).unwrap();
    let list = codepursuit()
        .args(["skills", "list", "--config"])
        .arg(&config)
        .arg("--json")
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let catalog: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(catalog["skills"][0]["name"], "review");
    assert_eq!(catalog["skills"][0]["disable_model_invocation"], false);
    assert_eq!(catalog["skills"][0]["automatic_enabled"], false);
    assert_eq!(
        catalog["skills"][0]["path"],
        ".agents/skills/review/SKILL.md"
    );
    assert!(!String::from_utf8_lossy(&list.stdout).contains("Read first, then report."));
    let show = codepursuit()
        .args(["skills", "show", "--config"])
        .arg(&config)
        .args(["--json", "review"])
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let selected: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(selected["descriptor"]["disable_model_invocation"], false);
    assert_eq!(selected["descriptor"]["automatic_enabled"], false);
    assert_eq!(selected["text"], SKILL);
    assert!(!database.exists());
    assert!(!directory.path().join("not-created.db.cas").exists());
    assert_eq!(
        std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        SKILL
    );
}

#[test]
fn init_creates_private_usable_config_without_a_request_or_overwriting() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TestDirectory::new();
    let workspace = directory.path().join("empty workspace");
    std::fs::create_dir(&workspace).unwrap();
    let config_path = directory.path().join("state/project.json");
    let initialize = || {
        codepursuit()
            .current_dir(&workspace)
            .args(["init", "--config"])
            .arg(&config_path)
            .args(["--provider", "deepseek", "--model", "chosen-model"])
            .env("DEEPSEEK_API_KEY", "PRIVATE_INIT_KEY_MUST_NOT_BE_READ")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let output = initialize();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::read(&config_path).unwrap();
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    let config =
        codepursuit::ProductConfig::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(config.workspace_root(), workspace);
    assert!(config.database_path().is_absolute());
    assert_eq!(
        config.database_path(),
        PathBuf::from(format!("{}.db", config_path.display()))
    );
    assert!(
        !config.database_path().exists(),
        "setup must not start a Session"
    );
    assert_eq!(document["provider"]["model"], "chosen-model");
    assert_eq!(document["provider"]["credential_env"], "DEEPSEEK_API_KEY");
    assert_eq!(document["builtin_policy"], "coding");
    assert_eq!(document["approval_policy"], "ask");
    assert_eq!(document["instruction_policy"], "disabled");
    assert_eq!(
        std::fs::metadata(&config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(config_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("codepursuit doctor --config"), "{stdout}");
    assert!(stdout.contains("codepursuit tui --config"), "{stdout}");
    assert!(stdout.contains("No Provider request"), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "Session database: {}",
            config.database_path().display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("managed edits and offline checks run automatically"),
        "{stdout}"
    );
    assert!(!stdout.contains("PRIVATE_INIT_KEY_MUST_NOT_BE_READ"));
    assert!(
        !std::str::from_utf8(&bytes)
            .unwrap()
            .contains("PRIVATE_INIT_KEY_MUST_NOT_BE_READ")
    );

    let second = initialize();
    assert!(!second.status.success());
    assert_eq!(std::fs::read(&config_path).unwrap(), bytes);

    let missing = directory.path().join("must-not-create/config.json");
    let output = codepursuit()
        .args(["init", "--config"])
        .arg(&missing)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!missing.parent().unwrap().exists());
}

#[test]
fn init_instruction_policies_save_and_discover_the_actual_sources() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let home = directory.path().join("home");
    let config_home = directory.path().join("xdg-config");
    let personal = config_home.join("codepursuit");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&personal).unwrap();
    std::fs::write(personal.join("AGENTS.md"), "personal rule body\n").unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "project rule body\n").unwrap();
    std::fs::write(workspace.join("CLAUDE.md"), "claude rule body\n").unwrap();
    let write_skill = |root: &Path, relative: &str, name: &str, manual_only: bool| {
        let path = root.join(relative).join(name).join("SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "---\nname: {name}\ndescription: Test Skill\ndisable-model-invocation: {manual_only}\n---\nprivate Skill body\n"
            ),
        )
        .unwrap();
    };
    for name in ["personal-only", "shared", "blocked"] {
        write_skill(&personal, "skills", name, false);
    }
    write_skill(&personal, "skills", "personal-manual", true);
    write_skill(&workspace, ".agents/skills", "project-only", false);
    write_skill(&workspace, ".agents/skills", "shared", true);
    std::fs::create_dir_all(workspace.join(".agents/skills/blocked")).unwrap();

    for policy in ["disabled", "personal", "agents", "agents_and_claude"] {
        let config_path = directory.path().join(format!("{policy}/config.json"));
        let initialized = codepursuit()
            .current_dir(&workspace)
            .args(["init", "--config"])
            .arg(&config_path)
            .args([
                "--provider",
                "deepseek",
                "--model",
                "chosen-model",
                "--instruction-policy",
                policy,
            ])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("DEEPSEEK_API_KEY", "INIT_PRIVATE_CREDENTIAL")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            initialized.status.success(),
            "{policy}: {}",
            String::from_utf8_lossy(&initialized.stderr)
        );
        let text = std::fs::read_to_string(&config_path).unwrap();
        let document: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(document["instruction_policy"], policy);
        assert!(!Path::new(document["database_path"].as_str().unwrap()).exists());
        assert!(!text.contains("INIT_PRIVATE_CREDENTIAL"));
        let preview = String::from_utf8(initialized.stdout).unwrap();
        for path in [
            personal.join("AGENTS.md"),
            workspace.join("AGENTS.md"),
            workspace.join("CLAUDE.md"),
            personal.join("skills"),
            workspace.join(".agents/skills"),
        ] {
            assert!(
                preview.contains(path.to_str().unwrap()),
                "{policy}: missing {} in {preview}",
                path.display()
            );
        }
        assert!(preview.contains("Rule available:"), "{preview}");
        for path in [
            personal.join("skills/personal-manual/SKILL.md"),
            workspace.join(".agents/skills/shared/SKILL.md"),
        ] {
            assert!(
                preview.lines().any(|line| {
                    line.contains(path.to_str().unwrap())
                        && line.contains("manual-only (disable-model-invocation)")
                }),
                "{preview}"
            );
        }
        assert!(
            preview.contains("invalid project entry; any same-name personal Skill is hidden"),
            "{preview}"
        );
        assert!(
            preview.contains(&format!("Instruction policy: {policy}")),
            "{preview}"
        );
        assert!(!preview.contains("private Skill body"));
        assert!(!preview.contains("personal rule body"));
        assert!(!preview.contains("INIT_PRIVATE_CREDENTIAL"));

        let listed = codepursuit()
            .current_dir(&workspace)
            .args(["skills", "list", "--config"])
            .arg(&config_path)
            .arg("--json")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env_remove("DEEPSEEK_API_KEY")
            .output()
            .unwrap();
        assert!(
            listed.status.success(),
            "{policy}: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let catalog: Value = serde_json::from_slice(&listed.stdout).unwrap();
        assert_eq!(catalog["instruction_policy"], policy);
        let skills = catalog["skills"].as_array().unwrap();
        let find = |name: &str| skills.iter().find(|skill| skill["name"] == name);
        assert_eq!(find("personal-only").unwrap()["source"], "personal");
        assert_eq!(
            find("personal-only").unwrap()["automatic_enabled"],
            policy != "disabled"
        );
        assert_eq!(
            find("personal-only").unwrap()["disable_model_invocation"],
            false
        );
        let personal_manual = find("personal-manual").unwrap();
        assert_eq!(personal_manual["disable_model_invocation"], true);
        assert_eq!(personal_manual["automatic_enabled"], false);
        let shared = find("shared").unwrap();
        if policy == "personal" {
            assert_eq!(shared["source"], "personal");
            assert!(find("project-only").is_none());
            assert!(find("blocked").is_some());
        } else {
            assert_eq!(shared["source"], "workspace");
            assert!(find("project-only").is_some());
            assert!(find("blocked").is_none());
            assert!(
                catalog["shadowed_names"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|name| name == "blocked")
            );
        }
        assert_eq!(shared["disable_model_invocation"], policy != "personal");
        assert_eq!(shared["automatic_enabled"], policy == "personal");

        let manual_name = if policy == "personal" {
            "personal-manual"
        } else {
            "shared"
        };
        let listed_text = codepursuit()
            .current_dir(&workspace)
            .args(["skills", "list", "--config"])
            .arg(&config_path)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env_remove("DEEPSEEK_API_KEY")
            .output()
            .unwrap();
        assert!(listed_text.status.success());
        let listed_text = String::from_utf8(listed_text.stdout).unwrap();
        let manual_entry = listed_text
            .split(&format!("  {manual_name} — Test Skill\n"))
            .nth(1)
            .unwrap();
        assert!(
            manual_entry
                .lines()
                .take(2)
                .any(|line| line.contains("manual-only (disable-model-invocation)")),
            "{listed_text}"
        );
        if policy == "disabled" {
            assert!(
                listed_text.contains("disabled by instruction_policy"),
                "{listed_text}"
            );
            assert!(
                listed_text.contains("off under the current policy"),
                "{listed_text}"
            );
        }

        for json in [false, true] {
            let mut command = codepursuit();
            command
                .current_dir(&workspace)
                .args(["skills", "show", "--config"])
                .arg(&config_path);
            if json {
                command.arg("--json");
            }
            let shown = command
                .arg(manual_name)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &config_home)
                .env_remove("DEEPSEEK_API_KEY")
                .output()
                .unwrap();
            assert!(
                shown.status.success(),
                "{}",
                String::from_utf8_lossy(&shown.stderr)
            );
            if json {
                let selected: Value = serde_json::from_slice(&shown.stdout).unwrap();
                assert_eq!(selected["descriptor"]["name"], manual_name);
                assert_eq!(
                    selected["descriptor"]["source"],
                    if policy == "personal" {
                        "personal"
                    } else {
                        "workspace"
                    }
                );
                assert_eq!(selected["descriptor"]["disable_model_invocation"], true);
                assert_eq!(selected["descriptor"]["automatic_enabled"], false);
                assert!(
                    selected["text"]
                        .as_str()
                        .unwrap()
                        .contains("private Skill body")
                );
            } else {
                let selected = String::from_utf8(shown.stdout).unwrap();
                assert!(
                    selected.contains("manual-only (disable-model-invocation)"),
                    "{selected}"
                );
                assert!(selected.contains("private Skill body"), "{selected}");
                if policy == "disabled" {
                    assert!(
                        selected.contains("off under the current policy"),
                        "{selected}"
                    );
                }
            }
        }
        assert!(!Path::new(document["database_path"].as_str().unwrap()).exists());
    }
}

#[test]
fn init_reports_bad_sources_and_escapes_terminal_controls_without_loading_a_session() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace-\x1b[31m");
    let home = directory.path().join("home");
    let config_home = directory.path().join("xdg-config");
    let config_path = directory.path().join("config.json");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), [0xff]).unwrap();
    std::fs::create_dir_all(workspace.join(".agents/skills/broken")).unwrap();
    let output = codepursuit()
        .current_dir(&workspace)
        .args(["init", "--config"])
        .arg(&config_path)
        .args([
            "--provider",
            "deepseek",
            "--model",
            "model",
            "--instruction-policy",
            "agents",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("DEEPSEEK_API_KEY")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Rule issue:"), "{stdout}");
    assert!(stdout.contains("AGENTS.md"), "{stdout}");
    assert!(stdout.contains("UTF-8"), "{stdout}");
    assert!(
        stdout.contains("first Session will fail with the original error"),
        "{stdout}"
    );
    assert!(
        stdout.contains(".agents/skills/broken/SKILL.md"),
        "{stdout}"
    );
    assert!(stdout.contains("\\u{001B}[31m"), "{stdout}");
    assert!(!stdout.contains('\x1b'));
    let document: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(document["instruction_policy"], "agents");
    assert!(!Path::new(document["database_path"].as_str().unwrap()).exists());
}

fn interactive_instruction_init(
    workspace: &Path,
    config_path: &Path,
    home: &Path,
    config_home: &Path,
    response: &str,
    explicit_policy: Option<&str>,
) -> Output {
    const DRIVER: &str = r#"
import errno, os, pty, select, subprocess, sys, time
binary, workspace, config, response, policy = sys.argv[1:]
master, slave = pty.openpty()
args = [binary, 'init', '--config', config, '--provider', 'deepseek', '--model', 'model', '--permission-mode', 'ask']
if policy:
    args += ['--instruction-policy', policy]
process = subprocess.Popen(args, cwd=workspace, stdin=slave, stdout=slave, stderr=slave, close_fds=True)
os.close(slave)
output = bytearray()
sent = False
deadline = time.monotonic() + 10
while True:
    if time.monotonic() >= deadline:
        process.kill()
        process.wait()
        os.close(master)
        sys.stdout.buffer.write(output)
        sys.exit(124)
    readable, _, _ = select.select([master], [], [], 0.1)
    if readable:
        try:
            data = os.read(master, 65536)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            break
        if not data:
            break
        output.extend(data)
        if not sent and b'Instruction policy [' in output and response != '__NO_INPUT__':
            os.write(master, b'\x04' if response == '__EOF__' else response.encode() + b'\n')
            sent = True
    if process.poll() is not None and not readable:
        break
os.close(master)
sys.stdout.buffer.write(output)
sys.exit(process.wait())
"#;
    Command::new("python3")
        .arg("-c")
        .arg(DRIVER)
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .arg(workspace)
        .arg(config_path)
        .arg(response)
        .arg(explicit_policy.unwrap_or(""))
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env_remove("DEEPSEEK_API_KEY")
        .output()
        .unwrap()
}

#[test]
fn init_interactive_policy_selection_default_invalid_eof_and_flag_precedence() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let home = directory.path().join("home");
    let config_home = directory.path().join("xdg-config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    for (case, response, flag, expected) in [
        ("later", "", None, Some("disabled")),
        ("disabled", "disabled", None, Some("disabled")),
        ("personal", "personal", None, Some("personal")),
        ("agents", "agents", None, Some("agents")),
        (
            "claude",
            "agents_and_claude",
            None,
            Some("agents_and_claude"),
        ),
        ("flag", "__NO_INPUT__", Some("personal"), Some("personal")),
        ("invalid", "not-a-policy", None, None),
        ("eof", "__EOF__", None, None),
    ] {
        let config_path = directory.path().join(case).join("config.json");
        let output = interactive_instruction_init(
            &workspace,
            &config_path,
            &home,
            &config_home,
            response,
            flag,
        );
        let transcript = String::from_utf8_lossy(&output.stdout);
        if let Some(expected) = expected {
            assert!(output.status.success(), "{case}: {transcript}");
            let document: Value =
                serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
            assert_eq!(document["instruction_policy"], expected);
            assert!(!Path::new(document["database_path"].as_str().unwrap()).exists());
            assert!(
                transcript.contains(&format!("Instruction policy: {expected}")),
                "{transcript}"
            );
            if flag.is_some() {
                assert!(!transcript.contains("Instruction policy ["), "{transcript}");
            }
        } else {
            assert_eq!(output.status.code(), Some(2), "{case}: {transcript}");
            assert!(
                !config_path.parent().unwrap().exists(),
                "{case}: {transcript}"
            );
        }
    }
    let invalid_flag_path = directory.path().join("invalid-flag/config.json");
    let invalid_flag = codepursuit()
        .current_dir(&workspace)
        .args(["init", "--config"])
        .arg(&invalid_flag_path)
        .args([
            "--provider",
            "deepseek",
            "--model",
            "model",
            "--instruction-policy",
            "wrong",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(invalid_flag.status.code(), Some(2));
    assert!(!invalid_flag_path.parent().unwrap().exists());
}

#[test]
fn default_init_uses_private_xdg_paths_and_json_run_keeps_its_input_contract() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let home = directory.path().join("home");
    let config_home = directory.path().join("xdg-config");
    let data_home = directory.path().join("xdg-data");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&home).unwrap();

    let initialized = codepursuit()
        .current_dir(&workspace)
        .args(["init", "--provider", "deepseek", "--model", "chosen-model"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .env("DEEPSEEK_API_KEY", "DEFAULT_INIT_SECRET_MUST_NOT_BE_READ")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );

    let canonical_workspace = std::fs::canonicalize(&workspace).unwrap();
    let key = format!(
        "{:x}",
        Sha256::digest(canonical_workspace.as_os_str().as_bytes())
    );
    let config_path = config_home
        .join("codepursuit/workspaces")
        .join(&key)
        .join("config.json");
    let data_directory = data_home.join("codepursuit/workspaces").join(&key);
    let bytes = std::fs::read(&config_path).unwrap();
    let config = ProductConfig::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(config.workspace_root(), canonical_workspace);
    assert_eq!(config.database_path(), data_directory.join("session.db"));
    assert!(!config.database_path().exists());
    assert!(
        !data_directory.exists(),
        "init must not create Session data"
    );
    assert_eq!(
        std::fs::metadata(&config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(config_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let stdout = String::from_utf8(initialized.stdout).unwrap();
    assert!(stdout.contains("No Provider request was sent"), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "Session database: {}",
            data_directory.join("session.db").display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("  codepursuit doctor\n  codepursuit\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("DEFAULT_INIT_SECRET_MUST_NOT_BE_READ"));
    assert!(
        !std::str::from_utf8(&bytes)
            .unwrap()
            .contains("DEFAULT_INIT_SECRET_MUST_NOT_BE_READ")
    );

    let doctor = codepursuit()
        .current_dir(&workspace)
        .args(["doctor", "--json"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .unwrap();
    assert_eq!(doctor.status.code(), Some(4));
    assert!(serde_json::from_slice::<Value>(&doctor.stdout).is_ok());
    assert_eq!(
        String::from_utf8(doctor.stderr).unwrap(),
        format!("codepursuit: config {}\n", config_path.display())
    );

    let run = codepursuit()
        .current_dir(&workspace)
        .args(["run", "--json"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(2));
    assert!(run.stdout.is_empty());
    let run_error = String::from_utf8(run.stderr).unwrap();
    assert!(run_error.contains(&config_path.display().to_string()));
    assert!(run_error.contains("run requires a prompt when stdin is not a terminal"));
    assert!(!config.database_path().exists());

    let default_run = codepursuit()
        .current_dir(&workspace)
        .args(["run", "--json", "hello"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .env_remove("DEEPSEEK_API_KEY")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(default_run.status.code(), Some(3));
    assert!(default_run.stdout.is_empty());
    let default_run_error = String::from_utf8(default_run.stderr).unwrap();
    assert!(
        default_run_error.contains(&format!(
            "Configuration: source=nearest private Workspace config path={}",
            config_path.display()
        )),
        "{default_run_error}"
    );
    assert!(
        default_run_error.contains("model_source=config effort=default effort_source=config"),
        "{default_run_error}"
    );
    assert!(!config.database_path().exists());

    let resume = codepursuit()
        .current_dir(&workspace)
        .args(["resume", "--json", "existing-session"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(resume.status.code(), Some(2));
    assert!(resume.stdout.is_empty());
    let resume_error = String::from_utf8(resume.stderr).unwrap();
    assert!(resume_error.contains(&config_path.display().to_string()));
    assert!(resume_error.contains("resume requires input when stdin is not a terminal"));
    assert!(!config.database_path().exists());
}

#[test]
fn default_lookup_selects_the_nearest_workspace_and_does_not_skip_a_bad_match() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let nested = workspace.join("nested");
    let child = nested.join("src");
    let home = directory.path().join("home");
    let config_home = directory.path().join("xdg-config");
    let data_home = directory.path().join("xdg-data");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir(&home).unwrap();

    let initialize = |cwd: &Path, extra: &[&str]| {
        codepursuit_with_test_xdg(&home, &config_home, &data_home)
            .current_dir(cwd)
            .args(extra)
            .args(["--provider", "deepseek", "--model", "chosen-model"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let root_init = initialize(&workspace, &["init"]);
    assert!(
        root_init.status.success(),
        "{}",
        String::from_utf8_lossy(&root_init.stderr)
    );
    let nested_init = initialize(&nested, &["init"]);
    assert!(
        nested_init.status.success(),
        "{}",
        String::from_utf8_lossy(&nested_init.stderr)
    );
    let root_config = created_config_path(&root_init);
    let nested_config = created_config_path(&nested_init);
    assert_ne!(root_config, nested_config);

    let nearest = codepursuit_with_test_xdg(&home, &config_home, &data_home)
        .current_dir(&child)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(nearest.status.code(), Some(4));
    assert!(serde_json::from_slice::<Value>(&nearest.stdout).is_ok());
    assert!(
        String::from_utf8_lossy(&nearest.stderr).contains(&nested_config.display().to_string())
    );
    assert!(!String::from_utf8_lossy(&nearest.stderr).contains(&root_config.display().to_string()));

    let valid_nested_config = std::fs::read_to_string(&nested_config).unwrap();
    std::fs::write(&nested_config, b"{").unwrap();
    let invalid_nearest = codepursuit_with_test_xdg(&home, &config_home, &data_home)
        .current_dir(&child)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(invalid_nearest.status.code(), Some(2));
    assert!(invalid_nearest.stdout.is_empty());
    let error = String::from_utf8(invalid_nearest.stderr).unwrap();
    assert!(
        error.contains(&nested_config.display().to_string()),
        "{error}"
    );
    assert!(error.contains("exists but is invalid"), "{error}");
    assert!(
        !error.contains(&root_config.display().to_string()),
        "{error}"
    );

    let mut mismatched_config: Value = serde_json::from_str(&valid_nested_config).unwrap();
    mismatched_config["workspace_root"] = json!(
        std::fs::canonicalize(&workspace)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    );
    std::fs::write(
        &nested_config,
        serde_json::to_vec_pretty(&mismatched_config).unwrap(),
    )
    .unwrap();
    let mismatch = codepursuit_with_test_xdg(&home, &config_home, &data_home)
        .current_dir(&child)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(mismatch.status.code(), Some(2));
    assert!(mismatch.stdout.is_empty());
    let error = String::from_utf8(mismatch.stderr).unwrap();
    assert!(
        error.contains(&nested_config.display().to_string()),
        "{error}"
    );
    assert!(error.contains("names Workspace"), "{error}");
    assert!(
        !error.contains(&root_config.display().to_string()),
        "{error}"
    );
}

#[test]
fn explicit_relative_config_wins_over_default_and_init_keeps_its_adjacent_database() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let home = directory.path().join("home");
    let config_home = directory.path().join("xdg-config");
    let data_home = directory.path().join("xdg-data");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&home).unwrap();

    let default_init = codepursuit()
        .current_dir(&workspace)
        .args(["init", "--provider", "deepseek", "--model", "default-model"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(default_init.status.success());
    let default_config = created_config_path(&default_init);
    std::fs::write(&default_config, b"broken default").unwrap();

    let explicit_init = codepursuit()
        .current_dir(&workspace)
        .args([
            "init",
            "--config",
            "explicit.json",
            "--provider",
            "deepseek",
            "--model",
            "explicit-model",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        explicit_init.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit_init.stderr)
    );
    let explicit_path = workspace.join("explicit.json");
    let explicit_config =
        ProductConfig::from_json(&std::fs::read_to_string(&explicit_path).unwrap()).unwrap();
    assert_eq!(
        explicit_config.database_path(),
        workspace.join("explicit.json.db")
    );

    let doctor = codepursuit()
        .current_dir(&workspace)
        .args(["doctor", "--config", "explicit.json", "--json"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .unwrap();
    assert_eq!(doctor.status.code(), Some(4));
    assert!(serde_json::from_slice::<Value>(&doctor.stdout).is_ok());
    assert!(doctor.stderr.is_empty());
}

#[test]
fn init_ignores_relative_xdg_dirs_and_refuses_to_claim_existing_default_data() {
    let directory = TestDirectory::new();
    let home = directory.path().join("home");
    let workspace = directory.path().join("workspace");
    let config_workspace = directory.path().join("occupied-workspace");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&config_workspace).unwrap();

    let fallback_init = codepursuit()
        .current_dir(&workspace)
        .args([
            "init",
            "--provider",
            "deepseek",
            "--model",
            "fallback-model",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", "relative-config")
        .env("XDG_DATA_HOME", "")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        fallback_init.status.success(),
        "{}",
        String::from_utf8_lossy(&fallback_init.stderr)
    );
    let config_path = created_config_path(&fallback_init);
    assert!(config_path.starts_with(home.join(".config")));
    let config = ProductConfig::from_json(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(
        config
            .database_path()
            .starts_with(home.join(".local/share/codepursuit/workspaces"))
    );

    let collision_key = format!(
        "{:x}",
        Sha256::digest(
            std::fs::canonicalize(&config_workspace)
                .unwrap()
                .as_os_str()
                .as_bytes()
        )
    );
    let occupied_data = home
        .join(".local/share/codepursuit/workspaces")
        .join(&collision_key);
    let collision_config = home
        .join(".config/codepursuit/workspaces")
        .join(&collision_key)
        .join("config.json");
    std::fs::create_dir_all(&occupied_data).unwrap();
    let marker = occupied_data.join("session.db");
    std::fs::write(&marker, b"preserve existing data").unwrap();

    let refused = codepursuit()
        .current_dir(&config_workspace)
        .args(["init", "--provider", "deepseek", "--model", "new-model"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", "relative-config")
        .env("XDG_DATA_HOME", "")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("config is missing"));
    assert_eq!(std::fs::read(marker).unwrap(), b"preserve existing data");
    assert!(!collision_config.exists());
}

#[test]
fn default_resolution_reports_when_home_is_needed_but_unavailable() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let output = codepursuit()
        .current_dir(&workspace)
        .args(["doctor", "--json"])
        .env_remove("HOME")
        .env("XDG_CONFIG_HOME", "relative-config")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("HOME is unavailable; set HOME or an absolute XDG_CONFIG_HOME")
    );
}

fn created_config_path(output: &Output) -> PathBuf {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|line| line.starts_with("Created "))
        .unwrap();
    PathBuf::from(line.trim_start_matches("Created "))
}

#[test]
fn init_presets_generate_the_matching_api_surface_and_accept_explicit_lifetime() {
    let directory = TestDirectory::new();
    for (provider, surface, origin) in [
        ("openai", "responses", "https://api.openai.com"),
        ("anthropic", "messages", "https://api.anthropic.com"),
        (
            "gemini",
            "generate_content",
            "https://generativelanguage.googleapis.com",
        ),
        ("deepseek", "chat_completions", "https://api.deepseek.com"),
        ("zai", "chat_completions", "https://api.z.ai"),
        ("kimi", "chat_completions", "https://api.moonshot.ai"),
    ] {
        let path = directory.path().join(format!("{provider}.json"));
        let output = codepursuit()
            .args(["init", "--config"])
            .arg(&path)
            .args(["--workspace"])
            .arg(directory.path())
            .args([
                "--provider",
                provider,
                "--model",
                "account-model",
                "--access-days",
                "7",
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let config =
            codepursuit::ProductConfig::from_json(&std::fs::read_to_string(&path).unwrap())
                .unwrap();
        assert_eq!(config.provider_target().provider_kind().as_str(), provider);
        assert_eq!(config.provider_target().api_surface().name(), surface);
        assert_eq!(config.provider_target().endpoint().origin(), origin);
        assert_eq!(config.provider_target().model().as_str(), "account-model");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Provider access: 7 days."), "{stdout}");
    }
}

#[test]
fn init_reports_non_utf8_paths_without_panicking_or_creating_configuration() {
    use std::os::unix::ffi::OsStringExt;
    let directory = TestDirectory::new();
    let config = directory.path().join(std::ffi::OsString::from_vec(
        b"invalid-\xff/config.json".to_vec(),
    ));
    let output = codepursuit()
        .args(["init", "--config"])
        .arg(&config)
        .args(["--workspace"])
        .arg(directory.path())
        .args(["--provider", "deepseek", "--model", "account-model"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("UTF-8"));
    assert!(!config.parent().unwrap().exists());
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-binary-session-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn write_config(path: &Path, database: &Path, session_id: &SessionId) {
    let config = json!({
        "schema_version": 2,
        "database_path": database,
        "workspace_root": database.parent().unwrap(),
        "session_id": session_id,
        "workspace_id": "binary-read-workspace",
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "binary-read-destination-v1",
            "account_profile": "binary-read-profile",
            "api_revision": "2026-08-24",
            "model": "binary-read-model",
            "transport_options_fingerprint": "binary-read-transport-v1",
            "credential_env": "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ"
        },
        "builtin_policy": "read_only",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": { "expires_at_unix_ms": u64::MAX }
    });
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

fn product_descriptor() -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("openai").unwrap(),
            ProviderEndpointV1::new(
                "https://provider.invalid",
                "/v1",
                "binary-read-destination-v1",
            )
            .unwrap(),
            AccountProfileIdentity::profile("binary-read-profile").unwrap(),
            ProviderApiSurfaceV1::new("responses", "2026-08-24").unwrap(),
            ProviderModelIdentity::new("binary-read-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("binary-read-transport-v1").unwrap(),
        ),
        r#"{"schema_version":2,"builtin_policy":"read_only","instruction_policy":"disabled","builtin_tool_schema_version":1,"builtin_toolset_version":6}"#,
    )
    .unwrap()
}

fn create_product_runtime(directory: &TestDirectory, database: &Path, session_id: &SessionId) {
    let runtime = SessionRuntime::create(
        database,
        directory.path(),
        session_id.clone(),
        WorkspaceId::new("binary-read-workspace").unwrap(),
        &product_descriptor(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    drop(runtime);
}

fn commit_inspect_seed_action(
    journal: &mut SqliteRuntimeJournal,
    command_id: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new(command_id).unwrap(),
                revision,
                reduction,
                ledger,
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

fn output_with_stdin(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn version_and_packaged_guide_identify_the_reader_without_opening_a_workspace() {
    let version = codepursuit().arg("--version").output().unwrap();
    assert!(version.status.success() && version.stderr.is_empty());
    let text = String::from_utf8(version.stdout).unwrap();
    assert!(text.starts_with(&format!(
        "codepursuit {}\nSource ",
        env!("CARGO_PKG_VERSION")
    )));
    assert!(text.contains(env!("CODEPURSUIT_SOURCE")));
    let help = codepursuit().arg("--help").output().unwrap();
    assert!(String::from_utf8(help.stdout).unwrap().contains(&text));

    let guide = include_str!("../docs/distribution/SCHEMA_MIGRATION.md");
    let event = codepursuit_protocol::DURABLE_EVENT_SCHEMA_VERSION;
    for (name, label, format) in [
        (
            "SQLite database",
            "SQLite",
            codepursuit_storage::DATABASE_SCHEMA_VERSION.to_string(),
        ),
        (
            "Durable Event",
            "Durable Event",
            format!("{}.{}", event.major, event.minor),
        ),
        (
            "Product config",
            "Product config",
            codepursuit::PRODUCT_CONFIG_V2.to_string(),
        ),
    ] {
        assert!(text.contains(&format!("{label} {format}")), "{text}");
        assert!(guide.contains(&format!("| {name} | {format} |")), "{name}");
    }
}

#[test]
fn help_and_usage_keep_stdout_stderr_and_exit_codes_stable() {
    let help = codepursuit().arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(help.stderr.is_empty());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.starts_with("Usage:\n"));
    assert!(help.contains("codepursuit run [--config <config.json>]"));
    assert!(help.contains("codepursuit resume [--config <config.json>] [--json] [session]"));
    assert!(help.contains("codepursuit tui [--config <config.json>]"));
    assert!(help.contains("codepursuit sessions list --config <config.json> [--json]"));
    assert!(help.contains("codepursuit sessions show --config <config.json> [--json] <session>"));
    assert!(help.contains(
        "codepursuit inspect --config <config.json> [--usage [--prices <prices.json>]] [--json] <session>"
    ));
    assert!(help.contains(
        "codepursuit inspect --config <config.json> --research <research-session-id> [--usage [--prices <prices.json>]] [--json]"
    ));
    assert!(help.contains(
        "codepursuit inspect --config <config.json> --coding <coding-session-id> [--usage [--prices <prices.json>]] [--json]"
    ));
    assert!(help.contains(
        "codepursuit changes --config <config.json> [--workspace <workspace-id>] [--base <ref> | --staged] [--path <workspace-file>] [--json] [session]"
    ));
    assert!(help.contains("codepursuit checkpoint --config <config.json> [--json] <session>"));
    assert!(help.contains(
        "codepursuit rewind --config <config.json> [--json] [--apply --confirm-scope <preview-id>] [--to <checkpoint>] <session>"
    ));
    assert!(
        help.contains("codepursuit export --config <config.json> [--json | --markdown] <session>")
    );
    assert!(help.contains("codepursuit provider list [--json]"));
    assert!(help.contains("codepursuit provider models --config <config.json> [--json]"));
    assert!(help.contains("codepursuit provider probe --config <config.json> [--json]"));
    assert!(help.contains("up to 4 synthetic requests (3 on loopback HTTP)"));
    assert!(help.contains("The provider may charge for them."));
    assert!(help.contains("codepursuit config show --config <config.json> [--json]"));
    assert!(help.contains("codepursuit config set --config <config.json> [--json] <key> <value>"));
    assert!(help.contains("codepursuit config unset --config <config.json> [--json] <key>"));
    assert!(help.contains("codepursuit doctor [--config <config.json>] [--json]"));

    for (arguments, expected) in [
        (
            vec!["run", "--help"],
            "codepursuit run [--config <config.json>]",
        ),
        (
            vec!["resume", "--help"],
            "codepursuit resume [--config <config.json>]",
        ),
        (
            vec!["sessions", "list", "--help"],
            "codepursuit sessions list --config <config.json>",
        ),
        (
            vec!["export", "--help"],
            "Private copy. Questions, answers and tool results may include project data.",
        ),
        (
            vec!["export", "--help"],
            "For support, use export --diagnostic --preview. Review the report before sharing.",
        ),
        (
            vec!["provider", "probe", "--help"],
            "The provider may charge for them.",
        ),
        (
            vec!["provider", "models", "--help"],
            "codepursuit provider models --config <config.json>",
        ),
    ] {
        let command_help = codepursuit().args(arguments).output().unwrap();
        assert!(command_help.status.success());
        assert!(command_help.stderr.is_empty());
        assert!(
            String::from_utf8(command_help.stdout)
                .unwrap()
                .contains(expected)
        );
    }

    let direct_tui = codepursuit()
        .args(["--config", "unused.json"])
        .output()
        .unwrap();
    assert_eq!(direct_tui.status.code(), Some(2));
    assert!(direct_tui.stdout.is_empty());
    assert!(
        String::from_utf8(direct_tui.stderr)
            .unwrap()
            .contains("tui requires terminal stdin and stdout")
    );

    let unknown = codepursuit().arg("future-command").output().unwrap();
    assert_eq!(unknown.status.code(), Some(2));
    assert!(unknown.stdout.is_empty());
    let diagnostic = String::from_utf8(unknown.stderr).unwrap();
    assert!(diagnostic.contains("unknown command future-command"));
    assert!(diagnostic.contains("codepursuit headless <config.json>"));

    let omitted_session = codepursuit()
        .args(["resume", "--config", "must-not-be-read.json"])
        .output()
        .unwrap();
    assert_eq!(omitted_session.status.code(), Some(2));
    let diagnostic = String::from_utf8(omitted_session.stderr).unwrap();
    assert!(
        diagnostic.contains("resume requires one session when stdin or stdout is not a terminal")
    );
    assert!(!diagnostic.contains("read configuration"));

    let missing = codepursuit().arg("headless").output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("headless requires one config path")
    );

    let temporary = TestDirectory::new();
    let home = temporary.path().join("home");
    let xdg_config = temporary.path().join("xdg-config");
    std::fs::create_dir(&home).unwrap();
    let missing = codepursuit()
        .arg("run")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_DATA_HOME", temporary.path().join("xdg-data"))
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("run `codepursuit init` in the project root")
    );
    assert!(!xdg_config.exists(), "startup must not initialize a config");

    let unknown_option = codepursuit().args(["run", "--future"]).output().unwrap();
    assert_eq!(unknown_option.status.code(), Some(2));
    assert!(unknown_option.stdout.is_empty());
    assert!(
        String::from_utf8(unknown_option.stderr)
            .unwrap()
            .contains("unknown run option --future")
    );

    let missing = codepursuit().arg("sessions").output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("sessions requires `list`, `show`, or `delete`")
    );

    let missing = codepursuit().args(["sessions", "list"]).output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("sessions list requires --config <path>")
    );

    let missing = codepursuit()
        .args(["sessions", "show", "--config", "unused.json"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("sessions show requires one session")
    );

    let unknown_option = codepursuit()
        .args(["inspect", "--config", "unused.json", "--future", "session"])
        .output()
        .unwrap();
    assert_eq!(unknown_option.status.code(), Some(2));
    assert!(
        String::from_utf8(unknown_option.stderr)
            .unwrap()
            .contains("unknown inspect option --future")
    );
}

#[test]
fn read_only_session_commands_emit_human_and_versioned_json_without_credentials() {
    const DURABLE_INPUT: &str = "inspect \x1b[31mred\rinjected\nnext\tcolumn";
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-read-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let turn_id = TurnId::new("binary-read-turn").unwrap();
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new("binary-read-command").unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    attachments: Vec::new(),
                    source: codepursuit_core::TurnInputSource::User,
                    turn_id,
                    input: DURABLE_INPUT.to_owned(),
                }],
            )
            .unwrap(),
        JournalCommit::Committed
    );
    let cursor = journal.last_event_sequence().0;
    drop(journal);
    write_config(&config_path, &database, &session_id);

    let list = codepursuit()
        .args(["sessions", "list", "--config"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert!(list.stderr.is_empty());
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["schema_version"], 1);
    assert_eq!(list["configured_session_id"], session_id.as_str());
    assert_eq!(list["sessions"][0]["session_id"], session_id.as_str());
    assert_eq!(list["sessions"][0]["revision"], 1);
    assert_eq!(list["sessions"][0]["cursor"], cursor);
    assert!(list["sessions"][0]["lineage"].is_null());

    let show = codepursuit()
        .args(["sessions", "show", "--json", "--config"])
        .arg(&config_path)
        .arg(session_id.as_str())
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    assert!(show.stderr.is_empty());
    let show: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(show["schema_version"], 1);
    assert_eq!(show["session_id"], session_id.as_str());
    assert_eq!(show["configured"], true);
    assert_eq!(show["cursor"], cursor);
    assert_eq!(show["runtime"]["revision"], 1);
    assert!(show["lineage"].is_null());

    let inspect = codepursuit()
        .args(["inspect", "--config"])
        .arg(&config_path)
        .args(["--json", session_id.as_str()])
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "{}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    assert!(inspect.stderr.is_empty());
    let inspect: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(inspect["schema_version"], 2);
    assert_eq!(inspect["session_id"], session_id.as_str());
    assert_eq!(inspect["cursor"], cursor);
    assert_eq!(inspect["runtime"]["revision"], 1);
    assert_eq!(inspect["ledger_entries"], 1);
    assert_eq!(
        inspect["items"][0]["content"]["value"]["text"],
        DURABLE_INPUT
    );
    assert!(inspect.get("metadata").is_none());

    let list = codepursuit()
        .args(["sessions", "list", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(list_text.contains("inspect \\u{001B}[31mred\\rinjected next column"));
    assert_eq!(list_text.lines().count(), 2);
    let show = codepursuit()
        .args(["sessions", "show", "--config"])
        .arg(&config_path)
        .arg(session_id.as_str())
        .output()
        .unwrap();
    let inspect = codepursuit()
        .args(["inspect", "--config"])
        .arg(&config_path)
        .arg(session_id.as_str())
        .output()
        .unwrap();
    assert!(inspect.status.success());
    assert!(inspect.stderr.is_empty());
    let inspect_stdout = String::from_utf8(inspect.stdout.clone()).unwrap();
    assert!(inspect_stdout.contains("user: inspect \\u{001B}[31mred\\rinjected\nnext\tcolumn\n"));
    assert!(!inspect_stdout.contains('\x1b'));
    assert!(!inspect_stdout.contains('\r'));
    for output in [list, show, inspect] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(session_id.as_str()));
        assert!(stdout.to_ascii_lowercase().contains("revision"));
    }

    let missing = codepursuit()
        .args(["sessions", "show", "--config"])
        .arg(&config_path)
        .arg("missing-session")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(3));
    assert!(missing.stdout.is_empty());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("Session missing-session does not exist")
    );
}

#[test]
fn inspect_coding_child_reads_its_durable_rejection_note_without_creating_other_databases() {
    const NOTE: &str = "Add coverage before retrying this exact change.";
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let configured_session = SessionId::new("coding-inspect-parent").unwrap();
    write_config(&config_path, &database, &configured_session);

    let identity = "0123456789abcdef01234567";
    let child_session = SessionId::new(format!("coding-{identity}")).unwrap();
    let coding_root = database.with_added_extension("coding-data");
    std::fs::create_dir_all(&coding_root).unwrap();
    let child_database = coding_root.join(format!("{identity}.db"));
    let mut journal = SqliteRuntimeJournal::create(&child_database, child_session.clone()).unwrap();

    let turn_id = TurnId::new("coding-inspect-turn").unwrap();
    let attempt_id = ModelAttemptId::new("coding-inspect-attempt").unwrap();
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-start-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            source: TurnInputSource::User,
            turn_id: turn_id.clone(),
            input: "request a workspace change".to_owned(),
        }],
    );
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-start-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );

    let tool_call_id = ToolCallId::new("coding-inspect-call").unwrap();
    let effect_id = EffectId::new("coding-inspect-effect").unwrap();
    let arguments = r#"{"schema_version":1,"path":"note.txt"}"#;
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "coding-inspect-fixture",
            WorkspaceId::new("binary-read-workspace").unwrap(),
        )
        .unwrap(),
        "workspace.write.v1",
        arguments,
        vec!["workspace:note.txt:write".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id,
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let proposal =
        ToolProposal::new(tool_call_id.clone(), "workspace.write.v1", arguments).unwrap();
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-proposal",
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        },
        Vec::new(),
    );
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-intent",
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal,
            intent: intent.clone(),
        }],
    );
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-authorization",
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    let approval_id = ApprovalId::new("coding-inspect-approval").unwrap();
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-approval-request",
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
        Vec::new(),
    );
    commit_inspect_seed_action(
        &mut journal,
        "coding-inspect-approval-denial",
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
            decision: ApprovalDecision::Deny,
            rejection_note: Some(NOTE.to_owned()),
        },
        vec![SemanticLedgerEntry::ApprovalResolved {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: intent.digest().clone(),
            approval_id,
            decision: ApprovalDecision::Deny,
            rejection_note: Some(NOTE.to_owned()),
        }],
    );
    drop(journal);

    let human = codepursuit()
        .args(["inspect", "--config"])
        .arg(&config_path)
        .args(["--coding", child_session.as_str()])
        .output()
        .unwrap();
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(human.stderr.is_empty());
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains(&format!("Session: {}", child_session.as_str())));
    assert!(
        human.contains(&format!("rejection note: {NOTE}")),
        "{human}"
    );

    let json = codepursuit()
        .args(["inspect", "--config"])
        .arg(&config_path)
        .args(["--coding", child_session.as_str(), "--json"])
        .output()
        .unwrap();
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    assert!(json.stderr.is_empty());
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["session_id"], child_session.as_str());
    let tool = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["content"]["kind"] == "tool")
        .unwrap();
    assert_eq!(tool["content"]["value"]["approval"]["rejection_note"], NOTE);

    let missing_identity = "fedcba9876543210fedcba98";
    let missing_database = coding_root.join(format!("{missing_identity}.db"));
    let missing = codepursuit()
        .args(["inspect", "--config"])
        .arg(&config_path)
        .args(["--coding", &format!("coding-{missing_identity}")])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(
        !missing_database.exists(),
        "inspect must not create a missing child DB"
    );

    for arguments in [
        vec![
            "inspect",
            "--config",
            config_path.to_str().unwrap(),
            "--coding",
            "coding-../outside",
        ],
        vec![
            "inspect",
            "--config",
            config_path.to_str().unwrap(),
            "--coding",
            child_session.as_str(),
            "parent-session",
        ],
    ] {
        let rejected = codepursuit().args(arguments).output().unwrap();
        assert_eq!(rejected.status.code(), Some(2));
        assert!(rejected.stdout.is_empty());
    }
    assert!(!directory.path().join("outside.db").exists());
}

fn rewind_command_json(
    config: &Path,
    session: &SessionId,
    args: &[&str],
    expected_status: i32,
) -> Value {
    let output = codepursuit()
        .args(args)
        .arg("--config")
        .arg(config)
        .args(["--json", session.as_str()])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_status),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if expected_status == 0 {
        assert!(output.stderr.is_empty());
    }
    serde_json::from_slice(&output.stdout).unwrap()
}

fn rewind_preview_id(plan: &Value) -> &str {
    plan["preview_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .expect("rewind must return a nonempty preview_id")
}

#[test]
fn checkpoint_and_rewind_manage_durable_branches_without_provider_credentials() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-lifecycle-session").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    write_config(&config_path, &database, &session_id);
    let run = |args: &[&str], status| rewind_command_json(&config_path, &session_id, args, status);

    let checkpoint = run(&["checkpoint"], 0);
    assert_eq!(checkpoint["schema_version"], 2);
    assert_eq!(checkpoint["session_id"], session_id.as_str());
    assert_eq!(
        checkpoint["workspace_ids"],
        json!(["binary-read-workspace"])
    );
    assert_eq!(checkpoint["revision"], 0);
    let checkpoint_id = checkpoint["checkpoint_id"].as_str().unwrap();

    let dry_run = run(&["rewind"], 0);
    assert_eq!(dry_run["checkpoint_id"], checkpoint_id);
    assert_eq!(dry_run["managed_coverage"], "managed_full");
    assert_eq!(dry_run["unmanaged_workspace_coverage"], "not_enumerated");
    assert!(dry_run["outcome"].is_null());
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        1
    );

    for args in [
        &["rewind", "--apply"][..],
        &["rewind", "--apply", "--confirm-scope", "wrong-preview"],
    ] {
        let rejected = run(args, 4);
        assert_eq!(rejected["checkpoint_id"], checkpoint_id);
        assert_eq!(rejected["managed_coverage"], "managed_full");
        assert!(rejected["outcome"].is_null());
        assert_eq!(rewind_preview_id(&rejected), rewind_preview_id(&dry_run));
        assert_eq!(
            SqliteRuntimeJournal::list_sessions(&database)
                .unwrap()
                .len(),
            1
        );
    }

    let preview_id = rewind_preview_id(&dry_run);
    let apply = [
        "rewind",
        "--apply",
        "--confirm-scope",
        preview_id,
        "--to",
        checkpoint_id,
    ];
    let applied = run(&apply, 0);
    assert_eq!(applied["outcome"]["state"], "completed");
    let child_id = applied["outcome"]["child_session_id"].as_str().unwrap();
    let sessions = SqliteRuntimeJournal::list_sessions(&database).unwrap();
    assert_eq!(sessions.len(), 2);
    let child = sessions
        .iter()
        .find(|session| session.session_id().as_str() == child_id)
        .unwrap();
    let lineage = child.lineage().unwrap();
    assert_eq!(lineage.parent_session_id(), &session_id);
    assert_eq!(lineage.parent_checkpoint_id().as_str(), checkpoint_id);

    let stale = run(&apply, 4);
    assert_ne!(rewind_preview_id(&stale), preview_id);
    let refreshed = run(&["rewind", "--to", checkpoint_id], 0);
    assert_eq!(rewind_preview_id(&refreshed), rewind_preview_id(&stale));
    assert_eq!(refreshed["outcome"]["child_session_id"], child_id);
    assert_eq!(refreshed["outcome"]["state"], "completed");
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn checkpoint_and_rewind_reject_stale_parent_revision_and_changed_default_checkpoint() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-rewind-scope").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    write_config(&config_path, &database, &session_id);
    let run = |args: &[&str], status| rewind_command_json(&config_path, &session_id, args, status);
    let checkpoint = run(&["checkpoint"], 0);
    let checkpoint_id = checkpoint["checkpoint_id"].as_str().unwrap();
    let preview = run(&["rewind"], 0);
    assert_eq!(preview["checkpoint_id"], checkpoint_id);

    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let turn_id = TurnId::new("binary-rewind-later-turn").unwrap();
    commit_inspect_seed_action(
        &mut journal,
        "rewind-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            source: TurnInputSource::User,
            turn_id,
            input: "new work after preview".to_owned(),
        }],
    );
    commit_inspect_seed_action(
        &mut journal,
        "rewind-finish",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    drop(journal);

    let changed = run(&["rewind"], 0);
    assert_eq!(changed["checkpoint_id"], checkpoint_id);
    assert_eq!(changed["discarded_ledger_entries"], 1);
    let latest = run(&["checkpoint"], 0);
    let latest_id = latest["checkpoint_id"].as_str().unwrap();
    assert_ne!(latest_id, checkpoint_id);
    let switched = run(&["rewind"], 0);
    assert_eq!(switched["checkpoint_id"], latest_id);
    assert_eq!(switched["discarded_ledger_entries"], 0);

    let initial_id = rewind_preview_id(&preview);
    let changed_id = rewind_preview_id(&changed);
    assert_ne!(changed_id, initial_id);
    assert_ne!(rewind_preview_id(&switched), changed_id);
    for (args, current) in [
        (
            &[
                "rewind",
                "--apply",
                "--confirm-scope",
                initial_id,
                "--to",
                checkpoint_id,
            ][..],
            &changed,
        ),
        (
            &["rewind", "--apply", "--confirm-scope", changed_id],
            &switched,
        ),
    ] {
        let rejected = run(args, 4);
        assert_eq!(rejected["checkpoint_id"], current["checkpoint_id"]);
        assert_eq!(
            rejected["discarded_ledger_entries"],
            current["discarded_ledger_entries"]
        );
        assert_eq!(rewind_preview_id(&rejected), rewind_preview_id(current));
        assert!(rejected["outcome"].is_null());
        assert_eq!(
            SqliteRuntimeJournal::list_sessions(&database)
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn resume_reports_incompatible_provider_drift_before_credential_lookup() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-resume-drift-session").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    write_config(&config_path, &database, &session_id);
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["provider"]["destination_fingerprint"] = Value::String("changed-destination".to_owned());
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let output = output_with_stdin(
        codepursuit()
            .args(["resume", "--config"])
            .arg(&config_path)
            .arg(session_id.as_str()),
        b"continue\n",
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("workspace_root=matched"));
    assert!(diagnostic.contains("provider_target=changed"));
    assert!(diagnostic.contains("configuration=matched"));
    assert!(diagnostic.contains("credential=missing"));
    assert!(diagnostic.contains("resume.incompatible_drift"));
    assert!(!diagnostic.contains("product.credential_missing"));
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        1
    );

    config["provider"]["destination_fingerprint"] =
        Value::String("binary-read-destination-v1".to_owned());
    config["builtin_policy"] = Value::String("coding".to_owned());
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = output_with_stdin(
        codepursuit()
            .args(["resume", "--config"])
            .arg(&config_path)
            .arg(session_id.as_str()),
        b"continue\n",
    );
    assert_eq!(output.status.code(), Some(4));
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("provider_target=matched"));
    assert!(diagnostic.contains("configuration=changed"));

    let changed_root = directory.path().join("changed-root");
    std::fs::create_dir(&changed_root).unwrap();
    config["builtin_policy"] = Value::String("read_only".to_owned());
    config["workspace_root"] = Value::String(changed_root.to_string_lossy().into_owned());
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = output_with_stdin(
        codepursuit()
            .args(["resume", "--config"])
            .arg(&config_path)
            .arg(session_id.as_str()),
        b"continue\n",
    );
    assert_eq!(output.status.code(), Some(4));
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("workspace_root=changed"));
    assert!(diagnostic.contains("provider_target=matched"));
    assert!(diagnostic.contains("configuration=matched"));
}

#[test]
fn resume_rechecks_public_events_after_preflight_even_when_the_cursor_is_unchanged() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let path = directory.path().join("config.json");
    let session_id = SessionId::new("resume-recheck").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    write_config(&path, &database, &session_id);
    let config = ProductConfig::from_json(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let turn_id = TurnId::new("resume-turn").unwrap();
    commit_inspect_seed_action(
        &mut journal,
        "start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            source: TurnInputSource::User,
            turn_id,
            input: "original request".to_owned(),
        }],
    );
    commit_inspect_seed_action(
        &mut journal,
        "finish",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    drop(journal);
    assert!(
        config
            .resume_preflight(&session_id)
            .unwrap()
            .is_compatible()
    );

    // The owner lock is acquired after preflight. A valid event from the wrong
    // command leaves the projection cursor and every child count unchanged.
    let (preflight, prepared) = config.prepare_resume(&session_id).unwrap();
    assert!(preflight.is_compatible());
    let raw = rusqlite::Connection::open(&database).unwrap();
    assert_eq!(
        raw.execute(
            "UPDATE execution_events SET public_event_json = (
                 SELECT public_event_json FROM execution_events WHERE sequence = 2
             ) WHERE sequence = 1",
            [],
        )
        .unwrap(),
        1
    );
    drop(raw);
    let Err(error) = prepared.open(&database) else {
        panic!("prepared resume accepted an event that changed after preflight");
    };
    assert!(
        error
            .to_string()
            .contains("does not match its recovery-private fact"),
        "{error}"
    );
    let error = match config.open_existing_session(session_id) {
        Ok(_) => panic!("resume accepted an event that changed after preflight"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("does not match its recovery-private fact"),
        "{error}"
    );
}

#[test]
fn resume_opens_only_the_selected_session_and_requires_explicit_crash_recovery() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-resume-active-session").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let turn_id = TurnId::new("binary-resume-active-turn").unwrap();
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new("binary-resume-active-command").unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    attachments: Vec::new(),
                    source: codepursuit_core::TurnInputSource::User,
                    turn_id,
                    input: "unfinished work".to_owned(),
                }],
            )
            .unwrap(),
        JournalCommit::Committed
    );
    drop(journal);
    write_config(&config_path, &database, &session_id);

    let output = output_with_stdin(
        codepursuit()
            .args(["resume", "--config"])
            .arg(&config_path)
            .args(["--json", session_id.as_str()])
            .env(
                "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ",
                "fixture-secret",
            ),
        b"continue\n",
    );
    assert_eq!(output.status.code(), Some(4));
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("workspace_root=matched"));
    assert!(diagnostic.contains("provider_target=matched"));
    assert!(diagnostic.contains("configuration=matched"));
    assert!(diagnostic.contains("provider_capability=unknown"));
    assert!(diagnostic.contains("credential=present"));
    let view: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(view["session_id"], session_id.as_str());
    assert_eq!(view["runtime"]["revision"], 1);
    assert_eq!(view["runtime"]["turn"]["state"], "active");
    assert_eq!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len(),
        1
    );

    let missing_database = directory.path().join("missing.db");
    let missing_config = directory.path().join("missing-config.json");
    write_config(&missing_config, &missing_database, &session_id);
    let missing = output_with_stdin(
        codepursuit()
            .args(["resume", "--config"])
            .arg(&missing_config)
            .arg(session_id.as_str()),
        b"continue\n",
    );
    assert_eq!(missing.status.code(), Some(3));
    assert!(!missing_database.exists());
    let diagnostic = String::from_utf8(missing.stderr).unwrap();
    assert!(diagnostic.contains("SQLite Runtime database does not exist"));
    assert!(!diagnostic.contains("credential_missing"));
}

#[test]
fn provider_discovery_and_doctor_are_read_only_and_report_unknown_evidence() {
    let directory = TestDirectory::new();
    let database = directory.path().join("not-created.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-doctor-session").unwrap();
    write_config(&config_path, &database, &session_id);

    let providers = codepursuit()
        .args(["provider", "list", "--json"])
        .output()
        .unwrap();
    assert!(providers.status.success());
    assert!(providers.stderr.is_empty());
    let providers: Value = serde_json::from_slice(&providers.stdout).unwrap();
    assert_eq!(providers["schema_version"], 1);
    assert_eq!(providers["providers"].as_array().unwrap().len(), 7);
    assert!(
        providers["providers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|provider| provider["model_discovery"] == "on_request"
                && provider["live_verification"] == "not_run")
    );

    let models = codepursuit()
        .args(["provider", "models", "--config"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(models.status.success());
    assert!(models.stderr.is_empty());
    let models: Value = serde_json::from_slice(&models.stdout).unwrap();
    assert_eq!(models["provider_kind"], "openai");
    assert_eq!(models["model"], "binary-read-model");
    assert_eq!(models["capability_evidence"], "unknown");
    assert_eq!(models["credential_present"], false);
    assert_eq!(models["live_verification"], "not_run");

    let probe = codepursuit()
        .args(["provider", "probe", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert_eq!(probe.status.code(), Some(4));
    let diagnostic = String::from_utf8(probe.stderr).unwrap();
    assert!(diagnostic.contains("provider_probe.verification_blocked"));
    assert!(diagnostic.contains("no live request was sent"));
    let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(probe["schema_version"], 1);
    assert_eq!(probe["evidence_class"], "not_run");
    assert_eq!(probe["verification"], "verification_blocked");
    assert_eq!(probe["target"]["provider_kind"], "openai");
    assert_eq!(probe["target"]["model"], "binary-read-model");
    let probe_checks = probe["checks"].as_array().unwrap();
    assert_eq!(probe_checks.len(), 11);
    assert!(
        probe_checks
            .iter()
            .all(|check| check["status"] == "not_run")
    );
    for name in [
        "native_continuation",
        "cancellation",
        "streaming_text",
        "image_input",
        "thinking_configuration",
    ] {
        assert!(probe_checks.iter().any(|check| check["name"] == name));
    }
    let serialized_probe = serde_json::to_string(&probe).unwrap();
    assert!(!serialized_probe.contains("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ"));
    assert!(!database.exists());

    let probe = codepursuit()
        .args(["provider", "probe", "--config"])
        .arg(&config_path)
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert_eq!(probe.status.code(), Some(4));
    let text = String::from_utf8(probe.stdout).unwrap();
    assert!(text.contains("Verification: verification_blocked (basic checks only)"));
    assert!(text.contains("Checks: 0 passed, 0 failed, 0 unsupported, 11 not run"));
    assert!(!database.exists());

    let doctor = codepursuit()
        .args(["doctor", "--config"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(doctor.status.code(), Some(4));
    assert!(doctor.stderr.is_empty());
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doctor["schema_version"], 1);
    let checks = doctor["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|check| { check["code"] == "session.open" && check["status"] == "warning" })
    );
    assert!(checks.iter().any(|check| {
        check["code"] == "provider.credential"
            && check["status"] == "fail"
            && check["message"]
                .as_str()
                .unwrap()
                .contains("run doctor again")
    }));
    assert!(
        checks.iter().any(|check| {
            check["code"] == "provider.capability" && check["status"] == "warning"
        })
    );
    assert!(!database.exists());
}

#[test]
fn loopback_provider_commands_disclose_transport_and_not_required_credential_state() {
    let directory = TestDirectory::new();
    let database = directory.path().join("not-created.db");
    let config_path = directory.path().join("loopback-config.json");
    let session_id = SessionId::new("binary-loopback-session").unwrap();
    write_config(&config_path, &database, &session_id);

    let mut document: Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    document["provider"]["kind"] = json!("custom");
    document["provider"]["api_surface"] = json!("chat_completions");
    document["provider"]["origin"] = json!("http://127.0.0.1:11434");
    document["provider"]
        .as_object_mut()
        .unwrap()
        .remove("credential_env");
    std::fs::write(&config_path, serde_json::to_vec(&document).unwrap()).unwrap();

    let models = codepursuit()
        .args(["provider", "models", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert!(
        models.status.success(),
        "{}",
        String::from_utf8_lossy(&models.stderr)
    );
    let models: Value = serde_json::from_slice(&models.stdout).unwrap();
    assert_eq!(models["origin"], "http://127.0.0.1:11434");
    assert_eq!(models["transport"], "loopback_http");
    assert_eq!(models["credential_env"], Value::Null);
    assert_eq!(models["credential_present"], false);
    assert_eq!(models["credential_presence"], "not_required");
    assert_eq!(models["capability_evidence"], "unknown");
    assert_eq!(models["live_verification"], "not_run");
    assert!(!database.exists());

    let doctor = codepursuit()
        .args(["doctor", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let credential = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["code"] == "provider.credential")
        .unwrap();
    assert_eq!(credential["status"], "pass");
    assert!(
        credential["message"]
            .as_str()
            .unwrap()
            .contains("not required")
    );
    assert!(
        !credential["message"]
            .as_str()
            .unwrap()
            .contains("service is ready")
    );
    assert!(!database.exists());
}

#[test]
fn noninteractive_resume_discloses_the_saved_collaboration_mode() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-plan-run-session").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    SqliteRuntimeJournal::open(&database, session_id.clone())
        .unwrap()
        .update_collaboration_mode(SessionCollaborationMode::Plan)
        .unwrap();
    write_config(&config_path, &database, &session_id);

    let mut command = codepursuit();
    command
        .args(["resume", "--config"])
        .arg(&config_path)
        .arg(session_id.as_str());
    let output = output_with_stdin(&mut command, b"inspect the existing implementation");
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostics.contains("collaboration_mode=plan"),
        "noninteractive resume must disclose the saved Session mode before preflight: {diagnostics}"
    );
    assert!(
        !output.status.success(),
        "the fixture has no Provider credential and must not dispatch"
    );
}

#[test]
fn export_and_config_commands_expose_their_versioned_cli_contracts() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("binary-export-config-session").unwrap();
    create_product_runtime(&directory, &database, &session_id);
    write_config(&config_path, &database, &session_id);

    let exported = codepursuit()
        .args(["export", "--config"])
        .arg(&config_path)
        .args(["--json", session_id.as_str()])
        .output()
        .unwrap();
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    assert!(exported.stderr.is_empty());
    let exported: Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(exported["schema_version"], 2);
    assert_eq!(exported["session_id"], session_id.as_str());
    assert_eq!(exported["disclosure"]["redacted"], true);
    assert!(
        exported["disclosure"]["omitted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "credentials")
    );

    let updated = codepursuit()
        .args(["config", "set", "--config"])
        .arg(&config_path)
        .args(["--json", "provider.model", "binary-updated-model"])
        .output()
        .unwrap();
    assert!(updated.status.success());
    assert!(updated.stderr.is_empty());
    let updated: Value = serde_json::from_slice(&updated.stdout).unwrap();
    assert_eq!(updated["schema_version"], 1);
    assert_eq!(updated["updated"], true);
    assert_eq!(updated["key"], "provider.model");

    let shown = codepursuit()
        .args(["config", "show", "--config"])
        .arg(&config_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(shown.status.success());
    assert!(shown.stderr.is_empty());
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["provider"]["model"], "binary-updated-model");
    assert_eq!(
        shown["provider"]["credential_env"],
        "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ"
    );
}

#[test]
fn expired_startup_and_renewal_preserve_saved_session_bindings() {
    let directory = TestDirectory::new();
    let database = directory.path().join("expired.db");
    let config_path = directory.path().join("expired.json");
    let session_id = SessionId::new("expired-access-session").unwrap();
    write_config(&config_path, &database, &session_id);
    let update_expiry = |value: &str| {
        let updated = codepursuit()
            .args(["config", "set", "--config"])
            .arg(&config_path)
            .args(["egress.expires_at_unix_ms", value])
            .output()
            .unwrap();
        assert!(
            updated.status.success(),
            "{}",
            String::from_utf8_lossy(&updated.stderr)
        );
    };
    update_expiry("1");
    let startup = codepursuit()
        .args(["run", "--config"])
        .arg(&config_path)
        .arg("do not start this request")
        .output()
        .unwrap();
    let error = String::from_utf8(startup.stderr).unwrap();
    assert!(error.contains("product.egress_expired"), "{error}");
    assert!(error.contains("egress.expires_at_unix_ms"), "{error}");
    assert_eq!(startup.status.code(), Some(2));
    assert!(
        !database.exists(),
        "expired startup must not create a Session"
    );

    create_product_runtime(&directory, &database, &session_id);
    let expired = output_with_stdin(
        codepursuit()
            .args(["resume", "--config"])
            .arg(&config_path)
            .args(["--json", session_id.as_str()])
            .env(
                "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ",
                "placeholder-no-dispatch",
            ),
        b"/status\n",
    );
    assert_eq!(expired.status.code(), Some(2));
    let error = String::from_utf8(expired.stderr).unwrap();
    assert!(error.contains("product.egress_expired"), "{error}");

    // Local maintenance and configuration repair remain available while access is expired.
    let checkpoint = codepursuit()
        .args(["checkpoint", "--config"])
        .arg(&config_path)
        .arg(session_id.as_str())
        .output()
        .unwrap();
    assert!(
        checkpoint.status.success(),
        "{}",
        String::from_utf8_lossy(&checkpoint.stderr)
    );
    update_expiry(&u64::MAX.to_string());
    let renewed =
        ProductConfig::from_json(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(
        renewed
            .resume_preflight(&session_id)
            .unwrap()
            .is_compatible()
    );
    let reopened = renewed.open_existing_session(session_id.clone()).unwrap();
    assert_eq!(reopened.product_view().session_id, session_id);
    assert_eq!(reopened.product_view().cursor.0, 0);
}

#[test]
fn invalid_headless_config_fails_before_runtime_without_protocol_output() {
    let path = std::env::temp_dir().join(format!(
        "codepursuit-m6-invalid-config-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, r#"{"schema_version":2}"#).unwrap();
    let output = codepursuit().arg("headless").arg(&path).output().unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("product.invalid_json")
    );

    let output = codepursuit()
        .args(["run", "--config"])
        .arg(&path)
        .args(["--json", "prompt"])
        .output()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("product.invalid_json")
    );
}

#[test]
fn invocation_disclosure_is_visible_before_credentials_and_first_in_headless() {
    let directory = TestDirectory::new();
    let database = directory.path().join("disclosure.db");
    let config_path = directory.path().join("disclosure.json");
    let session_id = SessionId::new("binary-disclosure-session").unwrap();
    write_config(&config_path, &database, &session_id);

    let missing = codepursuit()
        .args(["run", "--config"])
        .arg(&config_path)
        .args(["--json", "inspect disclosure"])
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(3));
    assert!(missing.stdout.is_empty());
    let diagnostic = String::from_utf8(missing.stderr).unwrap();
    assert!(diagnostic.contains("capability=unknown"));
    assert!(diagnostic.contains("presence=missing"));
    assert!(diagnostic.contains("read=workspace_root"));
    assert!(diagnostic.contains("managed_mutations=disabled"));
    assert!(diagnostic.contains("selected=strong_fail_closed"));
    assert!(!diagnostic.contains("observed=not_run_this_invocation"));
    assert!(diagnostic.contains("product.credential_missing"));
    assert!(!database.exists());

    let missing_headless = codepursuit()
        .arg("headless")
        .arg(&config_path)
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert_eq!(missing_headless.status.code(), Some(3));
    let first_missing: Value = serde_json::from_slice(
        missing_headless
            .stdout
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first_missing["kind"], "invocation.disclosure");
    assert_eq!(
        first_missing["payload"]["credential"]["presence"],
        "missing"
    );
    assert_ne!(
        first_missing["payload"]["sandbox"]["observed"],
        "not_run_this_invocation"
    );
    assert!(
        String::from_utf8(missing_headless.stderr)
            .unwrap()
            .contains("product.credential_missing")
    );
    assert!(!database.exists());

    let secret = "binary-disclosure-secret-canary";
    let headless = codepursuit()
        .arg("headless")
        .arg(&config_path)
        .env(
            "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ",
            secret,
        )
        .output()
        .unwrap();
    assert!(
        headless.status.success(),
        "{}",
        String::from_utf8_lossy(&headless.stderr)
    );
    let first = String::from_utf8_lossy(&headless.stdout)
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let first: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["kind"], "invocation.disclosure");
    assert!(first["payload"].get("approval_authority").is_none());
    assert_eq!(first["required"], true);
    assert_eq!(first["session_id"], session_id.as_str());
    assert_eq!(
        first["payload"]["provider"]["data_scope"],
        "conversation_and_workspace_context"
    );
    assert_eq!(first["payload"]["credential"]["presence"], "present");
    assert_eq!(first["payload"]["credential"]["last_validation"], "not_run");
    assert_eq!(
        first["payload"]["workspace"]["read_scope"],
        "workspace_root"
    );
    assert_eq!(
        first["payload"]["workspace"]["managed_mutation_scope"],
        "disabled"
    );
    assert_eq!(
        first["payload"]["sandbox"]["selected_policy"],
        "strong_fail_closed"
    );
    assert_ne!(
        first["payload"]["sandbox"]["observed"],
        "not_run_this_invocation"
    );
    assert_eq!(
        first["payload"]["provider_egress"]["status"],
        "configured_not_dispatched"
    );
    assert!(!String::from_utf8_lossy(&headless.stdout).contains(secret));
    assert!(!String::from_utf8_lossy(&headless.stderr).contains(secret));

    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    journal
        .update_model_settings_with_observation(
            codepursuit_core::ProviderModelIdentity::new("saved-session-model").unwrap(),
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap();
    drop(journal);
    let reopened = codepursuit()
        .arg("headless")
        .arg(&config_path)
        .env(
            "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ",
            secret,
        )
        .output()
        .unwrap();
    assert!(
        reopened.status.success(),
        "{}",
        String::from_utf8_lossy(&reopened.stderr)
    );
    let disclosure: Value =
        serde_json::from_slice(reopened.stdout.split(|byte| *byte == b'\n').next().unwrap())
            .unwrap();
    assert_eq!(
        disclosure["payload"]["provider"]["model"],
        "saved-session-model"
    );
}

#[test]
fn headless_local_approvals_are_explicit_and_reject_unsupported_policies_before_disclosure() {
    for policy in ["ask", "auto", "interactive"] {
        let directory = TestDirectory::new();
        let database = directory.path().join("local-approval.db");
        let config_path = directory.path().join("local-approval.json");
        let session_id = SessionId::new(format!("local-approval-{policy}")).unwrap();
        write_config(&config_path, &database, &session_id);
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        config["approval_policy"] = json!(policy);
        std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

        let output = codepursuit()
            .args(["headless"])
            .arg(&config_path)
            .arg("--local-approvals")
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        let first: Value =
            serde_json::from_slice(output.stdout.split(|byte| *byte == b'\n').next().unwrap())
                .unwrap();
        assert_eq!(first["kind"], "invocation.disclosure");
        assert_eq!(first["payload"]["approval_policy"], policy);
        assert_eq!(first["payload"]["approval_authority"], "local");
        assert!(String::from_utf8_lossy(&output.stderr).contains("product.credential_missing"));
        assert!(!database.exists());
    }

    for policy in ["external", "full"] {
        let directory = TestDirectory::new();
        let database = directory.path().join("unsupported-local-approval.db");
        let config_path = directory.path().join("unsupported-local-approval.json");
        let session_id = SessionId::new(format!("unsupported-local-approval-{policy}")).unwrap();
        write_config(&config_path, &database, &session_id);
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        config["approval_policy"] = json!(policy);
        if policy == "external" {
            config["external_approval_env"] = json!("CODEPURSUIT_TEST_EXTERNAL_APPROVAL");
        }
        std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

        let output = codepursuit()
            .args(["headless"])
            .arg(&config_path)
            .arg("--local-approvals")
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("requires approval_policy ask, auto, or interactive")
        );
        assert!(!database.exists());
    }
}

#[test]
fn headless_session_flag_requires_an_existing_session_without_creating_a_database() {
    let directory = TestDirectory::new();
    let database = directory.path().join("missing-existing-session.db");
    let config_path = directory.path().join("missing-existing-session.json");
    write_config(
        &config_path,
        &database,
        &SessionId::new("headless-default-session").unwrap(),
    );

    let output = codepursuit()
        .args(["headless"])
        .arg(&config_path)
        .args(["--session", "headless-target-session"])
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("headless.session_not_found"));
    assert!(!database.exists());
}

#[test]
fn headless_discloses_the_saved_anthropic_speed_on_reopen() {
    for (saved, loaded) in [
        (Some("fast"), Some("standard")),
        (Some("standard"), Some("fast")),
        (None, Some("fast")),
        (Some("fast"), None),
    ] {
        let directory = TestDirectory::new();
        let database = directory.path().join("speed.db");
        let path = directory.path().join("config.json");
        let session = SessionId::new("saved-speed").unwrap();
        write_config(&path, &database, &session);
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["provider"]["kind"] = json!("anthropic");
        let open = |config: &Value, existing: bool| {
            std::fs::write(&path, serde_json::to_vec(config).unwrap()).unwrap();
            let mut command = codepursuit();
            command.arg("headless").arg(&path);
            if existing {
                command.args(["--session", session.as_str()]);
            }
            let output = command
                .env(
                    "CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ",
                    "synthetic",
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let first: Value =
                serde_json::from_slice(output.stdout.split(|b| *b == b'\n').next().unwrap())
                    .unwrap();
            assert_eq!(first["kind"], "invocation.disclosure");
            assert_eq!(first["session_id"], session.as_str());
            first
        };
        config["provider"]["anthropic_speed"] = json!(saved);
        let initial = open(&config, false);
        let expected = saved.map(Value::from);
        assert_eq!(
            initial["payload"]["provider"].get("anthropic_speed"),
            expected.as_ref()
        );

        config["session_id"] = json!("different-default");
        config["provider"]["model"] = json!("new-default-model");
        config["provider"]["anthropic_speed"] = json!(loaded);
        let reopened = open(&config, true);
        let provider = &reopened["payload"]["provider"];
        assert_eq!(provider["model"], "binary-read-model");
        let inspected = codepursuit()
            .args(["inspect", "--json", "--config"])
            .arg(&path)
            .arg(session.as_str())
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap();
        assert!(
            inspected.status.success(),
            "{}",
            String::from_utf8_lossy(&inspected.stderr)
        );
        let view: Value = serde_json::from_slice(&inspected.stdout).unwrap();
        assert_eq!(view.get("requested_anthropic_speed"), expected.as_ref());
        assert_eq!(
            provider.get("anthropic_speed"),
            view.get("requested_anthropic_speed"),
            "saved={saved:?} loaded={loaded:?}"
        );
    }
}

#[test]
fn local_invocation_provenance_uses_config_and_saved_session_branches() {
    let directory = TestDirectory::new();
    let state = directory.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let database = directory.path().join("session.db");
    let config_path = state.join("config.json");
    let relative_config = Path::new("state/config.json");
    let session_id = SessionId::new("provenance-session").unwrap();
    write_config(&config_path, &database, &session_id);

    let fresh = codepursuit()
        .current_dir(directory.path())
        .args(["run", "--config", "state/config.json", "--json", "hello"])
        .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert_eq!(fresh.status.code(), Some(3));
    let fresh_stderr = String::from_utf8(fresh.stderr).unwrap();
    assert!(
        fresh_stderr.contains(&format!(
            "Configuration: source=explicit --config path={}",
            directory.path().join(relative_config).display()
        )),
        "{fresh_stderr}"
    );
    assert!(
        fresh_stderr.contains("model_source=config effort=default effort_source=config"),
        "{fresh_stderr}"
    );
    assert!(!database.exists());

    create_product_runtime(&directory, &database, &session_id);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    journal
        .update_model_settings_with_observation(
            codepursuit_core::ProviderModelIdentity::new("binary-read-model").unwrap(),
            Some("high".to_owned()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    drop(journal);

    let same_model = output_with_stdin(
        codepursuit()
            .current_dir(directory.path())
            .args(["resume", "--config", "state/config.json", "--json"])
            .arg(session_id.as_str())
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ"),
        b"continue the saved task\n",
    );
    assert_eq!(same_model.status.code(), Some(4));
    let same_model_stderr = String::from_utf8(same_model.stderr).unwrap();
    assert!(
        same_model_stderr.contains("model_source=saved Session settings"),
        "{same_model_stderr}"
    );
    assert!(
        same_model_stderr.contains("model=binary-read-model model_source=saved Session settings"),
        "{same_model_stderr}"
    );
    assert!(
        same_model_stderr.contains("effort=high effort_source=saved Session settings"),
        "{same_model_stderr}"
    );
    assert!(same_model_stderr.contains("resume.credential_missing"));

    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["provider"]["model"] = Value::String("changed-config-model".to_owned());
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let saved_model = output_with_stdin(
        codepursuit()
            .current_dir(directory.path())
            .args(["resume", "--config", "state/config.json", "--json"])
            .arg(session_id.as_str())
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ"),
        b"continue the saved task\n",
    );
    assert_eq!(saved_model.status.code(), Some(4));
    let saved_model_stderr = String::from_utf8(saved_model.stderr).unwrap();
    assert!(
        saved_model_stderr.contains("model=binary-read-model model_source=saved Session settings"),
        "{saved_model_stderr}"
    );
    assert!(
        saved_model_stderr.contains("effort=high effort_source=saved Session settings"),
        "{saved_model_stderr}"
    );

    config["provider"]["origin"] = Value::String("https://other.invalid".to_owned());
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let changed_connection = output_with_stdin(
        codepursuit()
            .current_dir(directory.path())
            .args(["resume", "--config", "state/config.json", "--json"])
            .arg(session_id.as_str())
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ"),
        b"continue the saved task\n",
    );
    assert_eq!(changed_connection.status.code(), Some(4));
    let changed_connection_stderr = String::from_utf8(changed_connection.stderr).unwrap();
    assert!(
        changed_connection_stderr.contains(
            "model=changed-config-model model_source=config (saved Session connection differs)"
        ),
        "{changed_connection_stderr}"
    );
    assert!(
        !changed_connection_stderr.contains("model_source=saved Session settings"),
        "{changed_connection_stderr}"
    );
}

#[test]
fn oversized_config_is_rejected_at_the_read_bound() {
    let path = std::env::temp_dir().join(format!(
        "codepursuit-m6-oversized-config-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, vec![b' '; 128 * 1024 + 1]).unwrap();
    let output = codepursuit().arg("headless").arg(&path).output().unwrap();
    std::fs::remove_file(path).unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("config exceeds the 128 KiB limit")
    );
}

#[test]
fn one_turn_prompt_limit_is_64_kib_for_arguments_and_stdin() {
    let directory = TestDirectory::new();
    let database = directory.path().join("prompt-boundary.db");
    let config = directory.path().join("prompt-boundary.json");
    let session_id = SessionId::new("prompt-boundary-session").unwrap();
    write_config(&config, &database, &session_id);

    let exact = "x".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES - "中".len()) + "中";
    let oversized = format!("{exact}x");
    let run = |prompt: &str| {
        codepursuit()
            .args(["run", "--config"])
            .arg(&config)
            .arg(prompt)
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap()
    };
    let admitted_argument = run(&exact);
    assert_eq!(admitted_argument.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&admitted_argument.stderr).contains("credential"));
    let rejected_argument = run(&oversized);
    assert_eq!(rejected_argument.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&rejected_argument.stderr).contains("prompt exceeds the 64 KiB")
    );

    for prompt in [&exact, &oversized] {
        let mut command = codepursuit();
        command
            .args(["run", "--config"])
            .arg(&config)
            .env_remove("CODEPURSUIT_BINARY_READ_CREDENTIAL_MUST_NOT_BE_READ");
        let output = output_with_stdin(&mut command, prompt.as_bytes());
        if prompt == &exact {
            assert_eq!(output.status.code(), Some(3));
            assert!(String::from_utf8_lossy(&output.stderr).contains("credential"));
        } else {
            assert_eq!(output.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&output.stderr).contains("prompt exceeds the 64 KiB"));
        }
    }
    assert!(!database.exists());
}
