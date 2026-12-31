mod default_config;
mod diagnostic_export;
mod native_data;
mod project_catalog;
mod setup;
mod skills;
#[path = "terminal_text.rs"]
mod terminal_text;

use codepursuit::skill_import::{
    SkillImportFormat, SkillImportPreview, SkillImportRequest, SkillImportTarget,
    apply_skill_import, preview_skill_import,
};
use codepursuit::{
    BackgroundTaskSnapshot, ChangeFile, ChangePatch, ChangeScope, CliInvocation, CliOptions,
    ConfigFileError, DoctorReport, DoctorStatus, InstructionStatus, InvocationDisclosure,
    LocalConfigDisplay, ManagedHistoryEntry, McpAuthCommand, Product, ProductConfig, ProductError,
    ProductView, ProductViewContent, ProviderProbeReport, ProviderProbeVerification,
    RecordedVerification, ResumeBindingStatus, ResumePreflight, RewindBlocker, RewindCoverage,
    RewindLimitation, RewindOutcome, RewindPlan, RewindState, RunExit, RuntimeSnapshot,
    SelectedProjectSession, SessionDeleteReport, SessionDeleteRequest, SessionDeleteStatus,
    TuiDraftCache, TuiOutcome, UsageFinalityView, UsageSourceView, backup_data,
    compare_verification_files, data_usage, delete_sessions, export_session,
    invocation_disclosure_jsonl, list_workspace_changes, managed_mutation_history,
    mcp_auth_command, observe_strong_sandbox, probe_configured_provider, read_workspace_change,
    recorded_verifications, restore_data, runtime_snapshot_with_background_tasks,
    serve_configured_cli, serve_headless, serve_headless_with_approval_binding,
    serve_headless_with_local_approvals, serve_tui, set_config, show_config, unset_config,
    verification_blocked_provider_probe, write_changes, write_managed_history,
    write_session_markdown,
};
use codepursuit_extensions::{LoadedSkill, SkillCatalog, SkillDescriptor};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{
    CheckpointId, EffectId, EventSequence, ModelAttemptId, Revision, SessionId, WorkspaceId,
};
use codepursuit_storage::{Checkpoint, SessionCatalogEntry, SessionLineage, SqliteRuntimeJournal};
use serde::Serialize;
use serde_json::json;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use terminal_text::{single_line_terminal_text, terminal_text};

const MAX_CONFIG_BYTES: usize = 128 * 1024;
const MAX_PROMPT_BYTES: usize = codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES;
const PROMPT_TOO_LARGE: &str = "prompt exceeds the 64 KiB UTF-8 text limit; use an interactive Session and /material add to select excerpts";
const SESSION_OUTPUT_SCHEMA_VERSION: u16 = 1;
const CHECKPOINT_OUTPUT_SCHEMA_VERSION: u16 = 2;
const REWIND_OUTPUT_SCHEMA_VERSION: u16 = 4;

#[derive(Clone, Copy)]
enum ConfigSelectionSource {
    Explicit,
    NearestWorkspace,
    ProjectCatalog,
}

impl ConfigSelectionSource {
    fn label(self) -> &'static str {
        match self {
            Self::Explicit => "explicit --config",
            Self::NearestWorkspace => "nearest private Workspace config",
            Self::ProjectCatalog => "cross-project Session selection",
        }
    }
}

#[derive(Clone, Copy)]
enum ModelSettingsSource {
    Config,
    SessionDescriptor,
    ConfigAfterConnectionMismatch,
}

impl ModelSettingsSource {
    fn label(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::SessionDescriptor => "saved Session settings",
            Self::ConfigAfterConnectionMismatch => "config (saved Session connection differs)",
        }
    }
}

#[derive(Clone)]
struct LocalInvocationContext {
    config_display: LocalConfigDisplay,
    model_settings_source: ModelSettingsSource,
}

fn local_invocation_context(
    config_path: PathBuf,
    config_source: ConfigSelectionSource,
    model_settings_source: ModelSettingsSource,
    config: &ProductConfig,
    disclosure: &InvocationDisclosure,
) -> io::Result<LocalInvocationContext> {
    Ok(LocalInvocationContext {
        config_display: LocalConfigDisplay::from_config(
            config_path,
            config_source.label(),
            std::path::absolute(&disclosure.workspace.root)?,
            config,
        ),
        model_settings_source,
    })
}
const USAGE: &str = "Usage:
  codepursuit
  codepursuit init [--config <config.json>] [--workspace <path>] [--provider <kind>] [--model <id>] [--permission-mode <ask|auto|full>] [--instruction-policy <disabled|personal|agents|agents_and_claude>] [--access-days <days>]
  codepursuit run [--config <config.json>] [--attach <file-path>] [--attach-stdin] [--json] [--] [prompt]
  codepursuit new [--config <config.json>] [--cli]
  codepursuit resume [--config <config.json>] [--json] [session]
  codepursuit resume --all
  codepursuit tui [--config <config.json>]
  codepursuit --config <config.json>
  codepursuit headless <config.json> [--session <existing-id>] [--local-approvals]
  codepursuit sessions list --config <config.json> [--json]
  codepursuit sessions list --all [--json]
  codepursuit sessions show --config <config.json> [--json] <session>
  codepursuit sessions delete --config <config.json> --preview [--json] <session>
  codepursuit sessions delete --config <config.json> --apply --confirm-scope <token> [--discard-unresolved] [--json] <session>
  codepursuit sessions delete --config <config.json> --retry [--json]
  codepursuit inspect --config <config.json> [--usage [--prices <prices.json>]] [--json] <session>
  codepursuit inspect --config <config.json> --research <research-session-id> [--usage [--prices <prices.json>]] [--json]
  codepursuit inspect --config <config.json> --coding <coding-session-id> [--usage [--prices <prices.json>]] [--json]
  codepursuit changes --config <config.json> [--workspace <workspace-id>] [--base <ref> | --staged] [--path <workspace-file>] [--json] [session]
  codepursuit changes --config <config.json> --history [--workspace <workspace-id>] --path <workspace-file> [--json] [session]
  codepursuit changes --config <config.json> --history --coding <child-id> [--path <file> [--mutation <id> --save <new-file>]] [--json] [parent-session]
  codepursuit changes --config <config.json> --check-files [--attempt <attempt-id> --effect <effect-id> | --list] [--json] [session]
  codepursuit checkpoint --config <config.json> [--json] <session>
  codepursuit rewind --config <config.json> [--json] [--apply --confirm-scope <preview-id>] [--to <checkpoint>] <session>
  codepursuit rewind --config <config.json> --copy-before <copy-id> [--to <checkpoint>] <session>
  codepursuit export --config <config.json> [--json | --markdown] <session>
    Private copy. Questions, answers and tool results may include project data.
  codepursuit export --config <config.json> --diagnostic [--preview] [--json | --markdown] <session>
    For support, use export --diagnostic --preview. Review the report before sharing.
  codepursuit backup --config <config.json> --output <new-directory> [--json]
  codepursuit restore --from <backup-directory> --output <new-directory> [--json]
  codepursuit restore --from <backup-directory> --output <new-directory> --project-copy <directory> [--linked-copy <directory>] --session <source-id> --as <new-id> [--json]
  codepursuit data usage --config <config.json> [--json]
  codepursuit skills list --config <config.json> [--json]
  codepursuit skills show --config <config.json> [--json] <name>
  codepursuit skills import --config <config.json> --format opencode-command --source <file.md> --name <name> --target <personal|workspace> [--description <text>] [--json] [--apply <preview-id>]
  codepursuit skills import --config <config.json> --format skill-directory --source <directory> --name <name> --target <personal|workspace> [--json] [--apply <preview-id>]
  codepursuit mcp login --config <config.json> <server-id>
  codepursuit mcp logout --config <config.json> <server-id>
  codepursuit mcp status --config <config.json> [server-id]
  codepursuit mcp reload --config <config.json> <session>
  codepursuit provider list [--json]
  codepursuit provider models --config <config.json> [--json]
  codepursuit provider probe --config <config.json> [--json] [--extended]
    Sends up to 4 synthetic requests (3 on loopback HTTP). The provider may charge for them.
    --extended checks configured thinking and adds up to 3 requests for native continuation,
    image input and cancellation. Stopping locally may still incur charges.
  codepursuit config show --config <config.json> [--json]
  codepursuit config set --config <config.json> [--json] <key> <value>  (tui_notifications: true|false; default false; provider.api_surface: DeepSeek accepts chat_completions or responses; approval_policy: ask=interactive approval, auto=bounded review for eligible requests, full=allow authorized intents without prompting; separate capability, sandbox and egress checks apply; legacy policies remain valid)
  codepursuit config unset --config <config.json> [--json] <key>
  codepursuit doctor [--config <config.json>] [--json]
  codepursuit feedback [--private]
    Print a local draft without opening a Session or sending anything.
    Use --private for exposed data or unexpected actions.
  codepursuit --help
  codepursuit --version

Without --config, init writes a private per-Workspace config; run, new, resume, tui, and doctor discover the nearest one. Use `sessions list --all` to discover saved default Workspace configs and `resume --all` to select across projects in a terminal. Bare codepursuit opens the TUI. Local startup output shows the selected absolute config path and source plus the effective model and native reasoning source. In TUI details and CLI /status, current model settings are shown as saved Session settings. TUI file suggestions follow Workspace .gitignore, include hidden files, and skip .git and symlinks; /open previews a known path, @ completes path text, /attach stages a whole path, and /attach-lines <start>:<end> <path> previews and stages an inclusive UTF-8 line range.";

fn version_info() -> String {
    let event = codepursuit_protocol::DURABLE_EVENT_SCHEMA_VERSION;
    format!(
        "codepursuit {}\nSource {}\nSQLite {} · Durable Event {}.{} · Product config {}",
        env!("CARGO_PKG_VERSION"),
        env!("CODEPURSUIT_SOURCE"),
        codepursuit_storage::DATABASE_SCHEMA_VERSION,
        event.major,
        event.minor,
        codepursuit::PRODUCT_CONFIG_V2,
    )
}

fn chinese_ui() -> bool {
    std::env::var_os("CODEPURSUIT_UI_LANGUAGE").is_some_and(|s| s == "zh")
}

fn feedback(arguments: &[OsString]) -> ExitCode {
    let private = match arguments {
        [] => false,
        [flag] if flag == "--private" => true,
        _ => {
            eprintln!(
                "Usage: codepursuit feedback [--private]\nLeave report details out of the command line."
            );
            return ExitCode::from(2);
        }
    };
    let (guidance, fields) = match (chinese_ui(), private) {
        (false, false) => (
            "Local draft only. Nothing sent. Use fictional examples.\nIf a Session will not open, preserve the original data and record both format\nversions. For private data or unexpected actions, use feedback --private.\nAsk your distributor for the project issue tracker before posting.",
            "What I tried (omit paths and names)\nExpected result\nActual result, error code and exit status\nHow to reproduce in an empty project",
        ),
        (false, true) => (
            "Private draft only. Nothing sent. Do not post in an issue.\nPause affected tasks, restrict shared copies and revoke exposed credentials.\nAsk your distributor privately who can receive the report and who can see it.\nKeep it local until confirmed. Omit secrets, project text and attachments.",
            "Approximate time and affected operation\nKnown impact and what is still unknown\nActions already taken\nPlease confirm receipt and explain how to check the fix.",
        ),
        (true, false) => (
            "本地草稿，尚未发送。请用虚构材料复现。\n会话打不开时先保留原件，记录实际和要求的格式号。\n涉及私人数据或意外操作时，请改用 feedback --private。\n公开反馈前，请向软件提供方核实项目的问题登记入口。",
            "执行的操作（省略路径和姓名）\n预期结果\n实际结果、错误码和退出码\n在空项目中的复现步骤",
        ),
        (true, true) => (
            "私密草稿，尚未发送。请勿发到问题区。\n先暂停相关任务、限制分享范围并撤销已泄露的凭据。\n私下向软件提供方核实接收人和可见范围。确认前请留在本机。\n请勿附上凭据、项目原文或附件。",
            "大致时间和受影响的操作\n已知影响和尚待确认的情况\n已采取的措施\n请确认收件并说明如何复查修复结果。",
        ),
    };
    output_result(
        "feedback",
        writeln!(
            io::stdout().lock(),
            "{guidance}\n\n{}\n\n{fields}",
            version_info()
        ),
    )
}

fn main() -> ExitCode {
    let mut arguments = std::env::args_os();
    let _program = arguments.next();
    let command = arguments.next();
    let arguments = arguments.collect::<Vec<_>>();
    if let Some(command) = command.as_ref()
        && let Some(help) = command_help(command, &arguments)
    {
        println!("{help}");
        return ExitCode::SUCCESS;
    }
    match command {
        Some(command) if command == "__internal-preview-role" => {
            run_internal_preview_role(arguments)
        }
        Some(command) if command == "init" => setup::run(arguments),
        Some(command) if command == "run" => run_cli(arguments),
        Some(command) if command == "new" => run_new(arguments),
        Some(command) if command == "resume" => run_resume(arguments),
        Some(command) if command == "tui" => run_tui(arguments),
        Some(command) if command == "sessions" => run_sessions(arguments),
        Some(command) if command == "inspect" => run_inspect(arguments),
        Some(command) if command == "changes" => run_changes(arguments),
        Some(command) if command == "checkpoint" => run_checkpoint(arguments),
        Some(command) if command == "rewind" => run_rewind(arguments),
        Some(command) if command == "provider" => run_provider(arguments),
        Some(command) if command == "config" => run_config(arguments),
        Some(command) if command == "export" => run_export(arguments),
        Some(command) if command == "backup" => run_data_copy("backup", arguments),
        Some(command) if command == "restore" => run_data_copy("restore", arguments),
        Some(command) if command == "data" => run_data(arguments),
        Some(command) if command == "skills" => run_skills(arguments),
        Some(command) if command == "mcp" => run_mcp(arguments),
        Some(command) if command == "doctor" => run_doctor(arguments),
        Some(command) if command == "feedback" => feedback(&arguments),
        Some(command) if command == "--config" => {
            if arguments.len() != 1 {
                return usage_error("codepursuit --config requires one config path");
            }
            run_tui(vec![command, arguments[0].clone()])
        }
        Some(command) if command == "headless" => {
            let arguments = match parse_headless_arguments(arguments) {
                Ok(arguments) => arguments,
                Err(message) => return usage_error(&message),
            };
            run_headless(arguments)
        }
        Some(command) if command == "--help" || command == "help" => {
            println!("{USAGE}\n\n{}", version_info());
            ExitCode::SUCCESS
        }
        Some(command) if command == "--version" => {
            println!("{}", version_info());
            ExitCode::SUCCESS
        }
        Some(command) => usage_error(&format!("unknown command {}", display_argument(&command))),
        None => run_tui(Vec::new()),
    }
}

fn run_internal_preview_role(arguments: Vec<OsString>) -> ExitCode {
    let Some((role, port, separator, argv)) = (|| {
        let mut arguments = arguments.into_iter();
        let role = arguments.next()?.into_string().ok()?;
        let port = arguments.next()?.into_string().ok()?.parse::<u16>().ok()?;
        let separator = arguments.next()?.into_string().ok()?;
        let argv = arguments
            .map(|argument| argument.into_string().ok())
            .collect::<Option<Vec<_>>>()?;
        Some((role, port, separator, argv))
    })() else {
        eprintln!("invalid private preview role invocation");
        return ExitCode::FAILURE;
    };
    if separator != "--" || argv.is_empty() {
        eprintln!("invalid private preview role invocation");
        return ExitCode::FAILURE;
    }
    match codepursuit_platform::run_preview_process_role(&role, port, &argv) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn command_help(command: &OsString, arguments: &[OsString]) -> Option<String> {
    let last = arguments.last()?;
    if last != "--help" {
        return None;
    }

    let mut path = vec![command.to_string_lossy().into_owned()];
    for argument in &arguments[..arguments.len() - 1] {
        if argument.to_string_lossy().starts_with('-') {
            return None;
        }
        path.push(argument.to_string_lossy().into_owned());
    }
    command_usage(&format!("codepursuit {}", path.join(" ")))
}

fn command_usage(prefix: &str) -> Option<String> {
    let mut selected = false;
    let lines = USAGE
        .lines()
        .filter(|line| {
            if !line.starts_with("    ") {
                selected = line
                    .trim_start()
                    .strip_prefix(prefix)
                    .is_some_and(|suffix| suffix.starts_with(char::is_whitespace));
            }
            selected
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| {
        let mut usage = format!("Usage:\n{}", lines.join("\n"));
        if prefix == "codepursuit run" {
            usage = usage.replace(" [--attach-stdin]", "\n                  [--attach-stdin]");
            usage.push_str(
                "\n\nExample:\n  codepursuit run --attach README.md \"Summarize this file\"",
            );
        }
        usage
    })
}

fn run_sessions(arguments: Vec<OsString>) -> ExitCode {
    match parse_sessions_arguments(arguments) {
        Ok(SessionsCommand::List { config_path, json }) => {
            let config = match read_product_config(&config_path) {
                Ok(config) => config,
                Err(exit) => return exit,
            };
            let sessions = match SqliteRuntimeJournal::list_sessions(config.database_path()) {
                Ok(sessions) => sessions,
                Err(error) => return command_error("sessions list", &error),
            };
            let result = if json {
                write_json(&SessionListOutput {
                    schema_version: SESSION_OUTPUT_SCHEMA_VERSION,
                    configured_session_id: config.session_id(),
                    sessions: sessions.iter().map(SessionListEntryOutput::from).collect(),
                })
            } else {
                write_session_list(&sessions, config.session_id())
            };
            output_result("sessions list", result)
        }
        Ok(SessionsCommand::ListAll { json }) => run_project_sessions_list(json),
        Ok(SessionsCommand::Show {
            config_path,
            json,
            session_id,
        }) => run_session_show(config_path, json, session_id),
        Ok(SessionsCommand::Delete {
            config_path,
            json,
            request,
        }) => run_session_delete(config_path, json, request),
        Err(message) => usage_error(&message),
    }
}

fn run_session_delete(config_path: PathBuf, json: bool, request: SessionDeleteRequest) -> ExitCode {
    let report = match delete_sessions(&config_path, request) {
        Ok(report) => report,
        Err(error) => return command_error("sessions delete", &error),
    };
    let result = if json {
        write_json(&report)
    } else {
        write_session_delete(&report)
    };
    if let Err(error) = result {
        return output_error("sessions delete", error);
    }
    if matches!(
        report.status,
        SessionDeleteStatus::Blocked | SessionDeleteStatus::CleanupPending
    ) {
        ExitCode::from(4)
    } else {
        ExitCode::SUCCESS
    }
}

fn write_session_delete(report: &SessionDeleteReport) -> io::Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let status = match report.status {
        SessionDeleteStatus::Preview => "preview; no data deleted",
        SessionDeleteStatus::Blocked => "blocked; no new deletion committed",
        SessionDeleteStatus::Deleted => "deleted; file cleanup complete",
        SessionDeleteStatus::CleanupPending => "cleanup_pending; Session deletion committed",
        SessionDeleteStatus::NoPending => "no_pending; no cleanup to continue",
    };
    writeln!(output, "Session deletion: {status}")?;
    for id in &report.selected_session_ids {
        writeln!(output, "  Session: {}", terminal_text(id))?;
    }
    for (kind, count) in &report.counts {
        let label = match kind.as_str() {
            "semantic_ledger" => "History entries",
            "session_input_drafts" => "Saved drafts",
            "follow_up_queue" => "Queued inputs",
            "checkpoints" => "Branch and restore points",
            "managed_mutations" => "Managed file changes",
            "background_process_tasks" => "Background processes",
            "background_research_tasks" => "Research tasks",
            "unclassified_child_entries" => "Unclassified child entries retained",
            _ => continue,
        };
        if *count != 0 {
            writeln!(output, "  {label}: {count}")?;
        }
    }
    for (kind, ids) in [
        ("research", &report.child_research_ids),
        ("coding", &report.child_coding_ids),
    ] {
        for id in ids {
            writeln!(output, "  {kind} child: {}", terminal_text(id))?;
        }
    }
    writeln!(
        output,
        "Exclusive CAS candidates: {} objects, {} bytes",
        report.cas_candidates, report.cas_candidate_bytes
    )?;
    if let Some(scope) = &report.scope_token {
        writeln!(output, "Scope token: {}", terminal_text(scope))?;
    }
    if report.status == SessionDeleteStatus::Preview && report.blockers.is_empty() {
        writeln!(
            output,
            "To delete this scope, use --apply --confirm-scope TOKEN with the same config and selected Session ID."
        )?;
    }
    for (kind, count) in &report.unresolved_counts {
        writeln!(output, "Unresolved {}: {count}", terminal_text(kind))?;
    }
    if !report.unresolved_counts.is_empty() {
        writeln!(
            output,
            "Discarding unresolved records loses their recovery history. External effects remain unknown; a detached process may still be running."
        )?;
    }
    for blocker in &report.blockers {
        writeln!(output, "Blocked: {}", terminal_text(blocker))?;
    }
    if let Some(message) = &report.message {
        writeln!(output, "{}", terminal_text(message))?;
    }
    if let Some(id) = &report.pending_operation_id {
        writeln!(output, "Pending cleanup: {}", terminal_text(id))?;
    }
    if matches!(
        report.status,
        SessionDeleteStatus::Deleted | SessionDeleteStatus::CleanupPending
    ) {
        writeln!(
            output,
            "Cleanup items completed: {}; retained for survivors: {}",
            report.cleanup_completed_count, report.cleanup_retained_count
        )?;
    }
    if report.status == SessionDeleteStatus::CleanupPending {
        writeln!(
            output,
            "Continue with `codepursuit sessions delete --config CONFIG --retry`."
        )?;
    }
    if report.configured_default_deleted {
        writeln!(
            output,
            "This scope includes the configured default Session. Config stays unchanged; use `codepursuit resume --config CONFIG SESSION_ID` for a survivor or `codepursuit new --config CONFIG` to start fresh."
        )?;
    }
    if report.status != SessionDeleteStatus::NoPending {
        writeln!(
            output,
            "Your project files and existing backups are preserved. Database size reduction and secure erasure are not guaranteed."
        )?;
    }
    Ok(())
}

fn run_project_sessions_list(json: bool) -> ExitCode {
    let catalog = match project_catalog::ProjectCatalog::load() {
        Ok(catalog) => catalog,
        Err(error) => return command_error("sessions list --all", &error),
    };
    let result = if json {
        catalog.write_json()
    } else {
        catalog.write_text().and_then(|()| catalog.write_issues())
    };
    if let Err(error) = result {
        return output_error("sessions list --all", error);
    }
    if catalog.is_incomplete() {
        ExitCode::from(4)
    } else {
        ExitCode::SUCCESS
    }
}

fn run_session_show(config_path: PathBuf, json: bool, session_id: SessionId) -> ExitCode {
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let journal =
        match SqliteRuntimeJournal::open_read_only(config.database_path(), session_id.clone()) {
            Ok(journal) => journal,
            Err(error) => return command_error("sessions show", &error),
        };
    let name = match journal.session_name() {
        Ok(name) => name,
        Err(error) => return command_error("sessions show", &error),
    };
    let background_tasks = match journal.list_background_process_tasks() {
        Ok(tasks) => tasks
            .into_iter()
            .map(|task| BackgroundTaskSnapshot {
                task_id: task.task_id,
                state: task.state.as_str().to_owned(),
                ready: task.ready,
                kind: "process".to_owned(),
                program: task.program,
                cwd: task.cwd,
                timeout_ms: task.timeout_ms,
                terminal_json: task.terminal_json,
                objective: None,
                child_session_id: None,
                model: None,
                effort: None,
            })
            .collect::<Vec<_>>(),
        Err(error) => return command_error("sessions show", &error),
    };
    let mut background_tasks = background_tasks;
    match journal.list_background_research_tasks() {
        Ok(tasks) => {
            background_tasks.extend(tasks.into_iter().map(|task| BackgroundTaskSnapshot {
                task_id: task.task_id,
                state: task.state.as_str().to_owned(),
                ready: true,
                kind: "research".to_owned(),
                program: "read-only research".to_owned(),
                cwd: None,
                timeout_ms: 120_000,
                terminal_json: task.terminal_json,
                objective: Some(task.objective),
                child_session_id: Some(task.child_session_id),
                model: Some(task.model),
                effort: task.effort,
            }))
        }
        Err(error) => return command_error("sessions show", &error),
    }
    let snapshot = runtime_snapshot_with_background_tasks(journal.projection(), background_tasks);
    let result = if json {
        write_json(&SessionShowOutput {
            schema_version: SESSION_OUTPUT_SCHEMA_VERSION,
            session_id: &session_id,
            name: name.as_deref(),
            configured: &session_id == config.session_id(),
            cursor: journal.last_event_sequence(),
            runtime: snapshot,
            lineage: journal.lineage().map(LineageOutput::from),
        })
    } else {
        write_session_show(
            &session_id,
            name.as_deref(),
            &snapshot,
            journal.last_event_sequence(),
            journal.lineage(),
            &session_id == config.session_id(),
        )
    };
    output_result("sessions show", result)
}

fn run_inspect(arguments: Vec<OsString>) -> ExitCode {
    let InspectArguments {
        config_path,
        json,
        target,
        usage,
        prices,
    } = match parse_inspect_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let (database_path, session_id) = match target {
        InspectTarget::Session(session_id) => (config.database_path().to_path_buf(), session_id),
        InspectTarget::Research(session_id) => {
            (research_database_path(&config, &session_id), session_id)
        }
        InspectTarget::CodingChild(session_id) => {
            (coding_child_database_path(&config, &session_id), session_id)
        }
    };
    let journal = match SqliteRuntimeJournal::open_read_only(&database_path, session_id) {
        Ok(journal) => journal,
        Err(error) => return command_error("inspect", &error),
    };
    if usage {
        let report = match codepursuit::UsageReport::read(&journal, prices.as_deref()) {
            Ok(report) => report,
            Err(error) => return command_error("inspect", &error),
        };
        let result = if json {
            write_json(&report.to_json())
        } else {
            write!(io::stdout().lock(), "{report}")
        };
        return output_result("inspect", result);
    }
    let view = ProductView::from_journal(&journal);
    let result = if json {
        write_json(&view)
    } else {
        write_inspect(&view)
    };
    output_result("inspect", result)
}

fn run_changes(arguments: Vec<OsString>) -> ExitCode {
    let ChangesArguments {
        config_path,
        scope,
        path,
        history,
        coding,
        check_files,
        workspace_id: requested_workspace_id,
        json,
        session_id,
    } = match parse_changes_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let session_id = session_id.unwrap_or_else(|| config.session_id().clone());
    if let Some(coding) = coding {
        return coding.run(&config, &session_id, path.as_deref(), json);
    }
    let (workspace_id, workspace_root) =
        match configured_workspace_root(&config, requested_workspace_id.as_ref()) {
            Ok(selected) => selected,
            Err(error) => return command_error("changes", &error),
        };
    let journal =
        match SqliteRuntimeJournal::open_read_only(config.database_path(), session_id.clone()) {
            Ok(journal) => journal,
            Err(error) => return command_error("changes", &error),
        };
    if let Some(selection) = check_files {
        return run_file_checks(&config, &journal, &session_id, selection, json);
    }
    if history {
        let path = path
            .as_deref()
            .expect("the changes parser requires a path for managed history");
        let cas_root = sibling_cas_root(config.database_path());
        let history =
            match managed_mutation_history(journal.projection(), workspace_id, path, |reference| {
                journal
                    .read_cas_blob(&cas_root, reference)
                    .map_err(|error| error.to_string())
            }) {
                Ok(history) => history,
                Err(error) => return command_error("changes", &error),
            };
        return native_data::show_history(&journal, workspace_id, path, &history, json);
    }
    let workspace = match ManagedWorkspace::open(workspace_root, workspace_id.clone()) {
        Ok(workspace) => workspace,
        Err(error) => return command_error("changes", &error),
    };
    if let Err(error) = journal.verify_workspace_root_binding(workspace.binding()) {
        return command_error("changes", &error);
    }
    let cancellation = ProcessCancellation::default();
    let listing = match list_workspace_changes(&workspace, &scope, &cancellation) {
        Ok(listing) => listing,
        Err(error) => return command_error("changes", &error),
    };
    let view = ProductView::from_journal(&journal);
    let verifications = recorded_verifications(&view);
    let selected_file = match path.as_ref() {
        Some(path) => match listing
            .files
            .iter()
            .find(|file| file.path.as_str() == path.as_str())
        {
            Some(file) => Some(file),
            None => {
                return command_error(
                    "changes",
                    &io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("path is not present in the selected change scope: {path}"),
                    ),
                );
            }
        },
        None => None,
    };
    let patch = match selected_file {
        Some(file) => match read_workspace_change(&workspace, &listing, file, &cancellation) {
            Ok(patch) => Some(patch),
            Err(error) => return command_error("changes", &error),
        },
        None => None,
    };
    let result = if json {
        write_json(&ChangesOutput {
            session_id: &session_id,
            workspace_id: &listing.workspace_id,
            scope: &listing.scope,
            base_commit: &listing.base_commit,
            files: &listing.files,
            verifications: &verifications,
            path: path.as_deref(),
            patch: patch.as_ref(),
        })
    } else {
        write_changes(
            &mut io::stdout().lock(),
            session_id.as_str(),
            &listing,
            &verifications,
            path.as_deref(),
            patch.as_ref(),
        )
    };
    output_result("changes", result)
}

fn run_file_checks(
    config: &ProductConfig,
    journal: &SqliteRuntimeJournal,
    session_id: &SessionId,
    selection: FileCheckSelection,
    json: bool,
) -> ExitCode {
    let view = ProductView::from_journal(journal);
    let checks = recorded_verifications(&view);
    if selection == FileCheckSelection::List {
        let result = if json {
            write_json(&json!({"session_id": session_id, "verifications": checks}))
        } else {
            let mut output = io::stdout().lock();
            RecordedVerification::file_check_history(&checks, true)
                .iter()
                .try_for_each(|line| writeln!(output, "{line}"))
        };
        return output_result("changes", result);
    }
    let identity = match &selection {
        FileCheckSelection::Exact(attempt, effect) => Some((attempt, effect)),
        _ => None,
    };
    let check = match RecordedVerification::select_file_check(&checks, identity) {
        Ok(check) => check,
        Err(message) => return command_error("changes", &message),
    };
    let comparison = match compare_verification_files(
        check,
        journal,
        |workspace_id| {
            let (id, root) = configured_workspace_root(config, Some(workspace_id))?;
            ManagedWorkspace::open(root, id.clone())
                .map(Arc::new)
                .map_err(|error| error.to_string())
        },
        || false,
    ) {
        Ok(comparison) => comparison,
        Err(error) => return command_error("changes", &error),
    };
    let result = if json {
        write_json(
            &json!({"session_id": session_id, "verification": check, "comparison": comparison}),
        )
    } else {
        let mut output = io::stdout().lock();
        check
            .describe_file_check(&comparison)
            .iter()
            .try_for_each(|line| writeln!(output, "{line}"))
    };
    output_result("changes", result)
}

fn sibling_cas_root(database_path: &Path) -> PathBuf {
    let mut cas_name = database_path
        .file_name()
        .unwrap_or_else(|| OsStr::new("runtime.db"))
        .to_os_string();
    cas_name.push(".cas");
    database_path.with_file_name(cas_name)
}

fn configured_workspace_root<'a>(
    config: &'a ProductConfig,
    requested_workspace_id: Option<&WorkspaceId>,
) -> Result<(&'a WorkspaceId, &'a Path), String> {
    match requested_workspace_id {
        None => Ok((config.workspace_id(), config.workspace_root())),
        Some(workspace_id) if workspace_id == config.workspace_id() => {
            Ok((config.workspace_id(), config.workspace_root()))
        }
        Some(workspace_id) => match config.linked_workspace() {
            Some((linked_id, linked_root)) if workspace_id == linked_id => {
                Ok((linked_id, linked_root))
            }
            _ => {
                let mut configured = vec![config.workspace_id().as_str().to_owned()];
                if let Some((linked_id, _)) = config.linked_workspace() {
                    configured.push(linked_id.as_str().to_owned());
                }
                Err(format!(
                    "Workspace ID {} is not configured; configured IDs: {}",
                    workspace_id.as_str(),
                    configured.join(", ")
                ))
            }
        },
    }
}

fn run_export(arguments: Vec<OsString>) -> ExitCode {
    let (config_path, format, session_id, purpose) = match parse_export_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let journal = match SqliteRuntimeJournal::open_read_only(config.database_path(), session_id) {
        Ok(journal) => journal,
        Err(error) => return command_error("export", &error),
    };
    if let ExportPurpose::Diagnostic { preview } = purpose {
        return output_result(
            "export",
            diagnostic_export::write_report(&journal, format, preview),
        );
    }
    let exported = export_session(&journal);
    let result = match format {
        ExportOutputFormat::PrettyJson => write_pretty_json(&exported),
        ExportOutputFormat::CompactJson => write_json(&exported),
        ExportOutputFormat::Markdown => write_session_markdown(&mut io::stdout().lock(), &exported),
    };
    output_result("export", result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportOutputFormat {
    PrettyJson,
    CompactJson,
    Markdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportPurpose {
    Private,
    Diagnostic { preview: bool },
}

fn parse_export_arguments(
    arguments: Vec<OsString>,
) -> Result<(PathBuf, ExportOutputFormat, SessionId, ExportPurpose), String> {
    let mut diagnostic = false;
    let mut preview = false;
    let mut config_path = None;
    let mut format = None;
    let mut session = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let selected_format = if argument == "--json" {
            Some(ExportOutputFormat::CompactJson)
        } else if argument == "--markdown" {
            Some(ExportOutputFormat::Markdown)
        } else {
            None
        };
        if let Some(selected_format) = selected_format {
            if let Some(previous) = format {
                if previous == selected_format {
                    return Err(format!(
                        "export accepts {} once",
                        match selected_format {
                            ExportOutputFormat::CompactJson => "--json",
                            ExportOutputFormat::Markdown => "--markdown",
                            ExportOutputFormat::PrettyJson => unreachable!(),
                        }
                    ));
                }
                return Err("export accepts either --json or --markdown, not both".to_owned());
            }
            format = Some(selected_format);
        } else if argument == "--diagnostic" {
            if diagnostic {
                return Err("export accepts --diagnostic once".to_owned());
            }
            diagnostic = true;
        } else if argument == "--preview" {
            if preview {
                return Err("export accepts --preview once".to_owned());
            }
            preview = true;
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err("export accepts --config once".to_owned());
            }
            let path = arguments
                .next()
                .ok_or_else(|| "export --config requires one path".to_owned())?;
            if path == "--diagnostic" || path == "--preview" {
                return Err("Use a path after --config, such as ./--diagnostic.".to_owned());
            }
            config_path = Some(path.into());
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown export option {}",
                display_argument(&argument)
            ));
        } else if session.is_some() {
            return Err("export accepts exactly one session".to_owned());
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "export session is not UTF-8".to_owned())?;
            session = Some(
                SessionId::new(value).map_err(|_| "export session must not be empty".to_owned())?,
            );
        }
    }
    let config_path = config_path.ok_or_else(|| "export requires --config <path>".to_owned())?;
    let session_id = session.ok_or_else(|| "export requires one session".to_owned())?;
    Ok((
        config_path,
        format.unwrap_or(ExportOutputFormat::PrettyJson),
        session_id,
        match (diagnostic, preview) {
            (true, preview) => ExportPurpose::Diagnostic { preview },
            (false, false) => ExportPurpose::Private,
            (false, true) => return Err("export --preview requires --diagnostic".to_owned()),
        },
    ))
}

fn run_data(arguments: Vec<OsString>) -> ExitCode {
    let mut arguments = arguments.into_iter();
    if arguments.next().as_deref() != Some(OsStr::new("usage")) {
        return usage_error("data requires `usage --config <path> [--json]`");
    }
    let (config_path, json) = match parse_config_json_arguments("data usage", arguments.collect()) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let report = match data_usage(config.database_path()) {
        Ok(report) => report,
        Err(error) => return command_error("data usage", &error),
    };
    let result = if json {
        write_json(&report)
    } else {
        let stdout = io::stdout();
        let mut output = stdout.lock();
        (|| {
            writeln!(output, "Local data file sizes")?;
            writeln!(
                output,
                "Database: {}",
                terminal_text(&report.database_path.display().to_string())
            )?;
            writeln!(
                output,
                "{:<12} {:>8} {:>14}  Name",
                "Category", "Files", "Bytes"
            )?;
            for entry in &report.entries {
                let name = entry
                    .path
                    .file_name()
                    .expect("usage entries are named data-group paths");
                writeln!(
                    output,
                    "{:<12} {:>8} {:>14}  {}",
                    entry.kind,
                    entry.files,
                    entry.bytes,
                    terminal_text(&name.to_string_lossy())
                )?;
            }
            writeln!(
                output,
                "{:<12} {:>8} {:>14}",
                "Total", report.total_files, report.total_bytes
            )?;
            writeln!(
                output,
                "Bytes are apparent file sizes observed during this query; active data may change."
            )?;
            Ok(())
        })()
    };
    output_result("data usage", result)
}

fn run_data_copy(command: &str, arguments: Vec<OsString>) -> ExitCode {
    let DataCopyArguments {
        input,
        output,
        json,
        project,
    } = match parse_data_copy_arguments(command, arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let report = match if command == "backup" {
        if !json {
            eprintln!(
                "Save separate copies of your project, linked workspace and coding worktrees, including Git and untracked files. Native backup includes Session records and captured content only."
            );
        }
        backup_data(&input, &output)
    } else if let Some(project) = &project {
        codepursuit::restore_project_copy(&input, &output, project)
    } else {
        restore_data(&input, &output)
    } {
        Ok(report) => report,
        Err(error) => return command_error(command, &error),
    };
    let result = if json {
        write_json(&report)
    } else {
        let stdout = io::stdout();
        let mut output = stdout.lock();
        (|| {
            writeln!(
                output,
                "{} complete: {}",
                command,
                terminal_text(&report.output.display().to_string())
            )?;
            writeln!(
                output,
                "{} databases, {} sessions, {} referenced blobs, {} pending mutations",
                report.databases, report.sessions, report.blobs, report.pending_mutations
            )?;
            writeln!(
                output,
                "{}: {}",
                if command == "backup" {
                    "Saved source configuration"
                } else {
                    "Restored configuration"
                },
                terminal_text(&report.config_path.display().to_string())
            )?;
            writeln!(
                output,
                "Private native data includes journals, CAS and research/coding children. Workspace/Git files, external tools, personal rules/Skills, OAuth state and environment credentials are separate."
            )?;
            if let Some(project) = &project {
                writeln!(
                    output,
                    "Resume {} with the restored configuration to work in your copies. Original Sessions keep their existing bindings.",
                    terminal_text(project.fork.as_str())
                )?;
            } else if command == "restore" {
                writeln!(
                    output,
                    "Inspect the restored history with this configuration. Resume requires the original Workspace identity and environment. To work in an independent copy, restore to another new directory with --project-copy, --session and --as."
                )?;
            }
            Ok(())
        })()
    };
    output_result(command, result)
}

struct DataCopyArguments {
    input: PathBuf,
    output: PathBuf,
    json: bool,
    project: Option<codepursuit::RestoreProject>,
}

fn parse_data_copy_arguments(
    command: &str,
    arguments: Vec<OsString>,
) -> Result<DataCopyArguments, String> {
    let input_option = if command == "backup" {
        "--config"
    } else {
        "--from"
    };
    let mut input = None;
    let mut project = native_data::ProjectOptions::default();
    let mut output = None;
    let mut json = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" && !json {
            json = true;
        } else if argument == input_option || argument == "--output" {
            let destination = if argument == input_option {
                &mut input
            } else {
                &mut output
            };
            if destination.is_some() {
                return Err(format!(
                    "{command} accepts {} once",
                    display_argument(&argument)
                ));
            }
            let value = arguments
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    format!(
                        "{command} {} requires one path",
                        display_argument(&argument)
                    )
                })?;
            *destination = Some(PathBuf::from(value));
        } else if command == "restore" {
            project.parse(&argument, &mut arguments)?;
        } else {
            return Err(format!(
                "unexpected {command} argument {}",
                display_argument(&argument)
            ));
        }
    }
    Ok(DataCopyArguments {
        input: input.ok_or_else(|| format!("{command} requires {input_option} <path>"))?,
        output: output.ok_or_else(|| format!("{command} requires --output <new-directory>"))?,
        json,
        project: project.finish()?,
    })
}

fn run_skills(arguments: Vec<OsString>) -> ExitCode {
    match parse_skills_arguments(arguments) {
        Ok(SkillsCommand::List { config_path, json }) => {
            let config = match read_product_config(&config_path) {
                Ok(config) => config,
                Err(exit) => return exit,
            };
            let policy = config.instruction_status().policy;
            let catalog = match config.discover_skills() {
                Ok(catalog) => catalog,
                Err(error) => return command_error("skills list", &error),
            };
            let result = if json {
                write_json(&skill_catalog_json(&catalog, policy))
            } else {
                let mut output = io::stdout().lock();
                skills::write_catalog(&mut output, &catalog, policy)
            };
            output_result("skills list", result)
        }
        Ok(SkillsCommand::Show {
            config_path,
            json,
            name,
        }) => {
            let config = match read_product_config(&config_path) {
                Ok(config) => config,
                Err(exit) => return exit,
            };
            let policy = config.instruction_status().policy;
            let skill = match config.load_skill(&name) {
                Ok(skill) => skill,
                Err(error) => return command_error("skills show", &error),
            };
            let result = if json {
                write_json(&loaded_skill_json(&skill, policy))
            } else {
                let mut output = io::stdout().lock();
                write_loaded_skill(&mut output, &skill, policy)
            };
            output_result("skills show", result)
        }
        Ok(SkillsCommand::Import {
            config_path,
            request,
            apply,
            json,
        }) => {
            let config = match read_product_config(&config_path) {
                Ok(config) => config,
                Err(exit) => return exit,
            };
            let preview = match apply {
                Some(preview_id) => apply_skill_import(&config, &request, &preview_id),
                None => preview_skill_import(&config, &request),
            };
            let preview = match preview {
                Ok(preview) => preview,
                Err(error) => return command_error("skills import", &error),
            };
            let result = if json {
                write_json(&preview)
            } else {
                let mut output = io::stdout().lock();
                write_skill_import_preview(&mut output, &preview)
            };
            output_result("skills import", result)
        }
        Err(message) => usage_error(&message),
    }
}

fn write_skill_import_preview(
    output: &mut impl Write,
    preview: &SkillImportPreview,
) -> io::Result<()> {
    writeln!(
        output,
        "Skill import: {}",
        if preview.applied {
            "applied"
        } else {
            "preview"
        }
    )?;
    writeln!(
        output,
        "Source: {}",
        single_line_terminal_text(&preview.source_path.display().to_string())
    )?;
    writeln!(
        output,
        "Target: {}",
        single_line_terminal_text(&preview.target_path.display().to_string())
    )?;
    writeln!(output, "Name: {}", single_line_terminal_text(&preview.name))?;
    if preview.changes.is_empty() {
        writeln!(output, "Changes: none")?;
    } else {
        writeln!(output, "Changes:")?;
        for change in &preview.changes {
            writeln!(output, "  - {}", single_line_terminal_text(change))?;
        }
    }
    if preview.blockers.is_empty() {
        writeln!(output, "Blockers: none")?;
    } else {
        writeln!(output, "Blockers:")?;
        for blocker in &preview.blockers {
            writeln!(output, "  - {}", single_line_terminal_text(blocker))?;
        }
    }
    if let Some(preview_id) = &preview.preview_id {
        writeln!(
            output,
            "Preview ID: {}",
            single_line_terminal_text(preview_id)
        )?;
    }
    if preview.files.is_empty() {
        writeln!(output, "Files: none")?;
    } else {
        writeln!(output, "Files:")?;
        for file in &preview.files {
            writeln!(
                output,
                "  - {} ({}, {} bytes, executable: {}, text: {})",
                single_line_terminal_text(&file.path),
                single_line_terminal_text(&file.kind),
                file.bytes,
                file.executable,
                file.text
            )?;
        }
    }
    match &preview.skill_text {
        Some(skill_text) => {
            writeln!(output, "Candidate SKILL.md:")?;
            write!(output, "{}", terminal_text(skill_text))?;
            if !skill_text.ends_with('\n') {
                writeln!(output)?;
            }
        }
        None => writeln!(output, "Candidate SKILL.md: unavailable")?,
    }
    Ok(())
}

fn run_mcp(arguments: Vec<OsString>) -> ExitCode {
    if arguments
        .first()
        .is_some_and(|argument| argument == "reload")
    {
        let parsed = parse_mcp_reload_arguments(arguments.into_iter().skip(1).collect());
        let (config_path, session_id) = match parsed {
            Ok(arguments) => arguments,
            Err(message) => return usage_error(&message),
        };
        let config = match read_product_config(&config_path) {
            Ok(config) => config,
            Err(exit) => return exit,
        };
        return run_mcp_reload(config, session_id);
    }
    let (command, config_path, server_id) = match parse_mcp_auth_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let result = match with_startup_interrupt(|cancellation| {
        let mut output = io::stdout().lock();
        mcp_auth_command(
            &config,
            command,
            server_id.as_deref(),
            cancellation,
            &mut output,
        )
    }) {
        Ok((result, _)) => result,
        Err(error) => return command_error("mcp signal handler", &error),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => command_error("mcp", &error),
    }
}

fn run_mcp_reload(config: ProductConfig, session_id: SessionId) -> ExitCode {
    let result = match with_startup_interrupt(|cancellation| {
        config.reload_mcp_session(session_id.clone(), cancellation, |server| {
            eprintln!("Loading {}", terminal_text(server));
        })
    }) {
        Ok((result, _)) => result,
        Err(error) => return command_error("mcp reload signal handler", &error),
    };
    match result {
        Ok(()) => {
            println!(
                "Updated MCP configuration binding for Session {}. Reopen it to activate the prepared registry.",
                terminal_text(session_id.as_str())
            );
            ExitCode::SUCCESS
        }
        Err(error) => command_error("mcp reload", &error),
    }
}

fn skill_descriptor_json(skill: &SkillDescriptor, policy: &str) -> serde_json::Value {
    let automatic =
        skills::automatic_skill_enabled(policy, &skill.source, skill.disable_model_invocation);
    let note = if skill.disable_model_invocation {
        Some(
            skill
                .invocation_note
                .as_deref()
                .unwrap_or("disable-model-invocation: true"),
        )
    } else if !automatic {
        Some("disabled by instruction_policy")
    } else {
        None
    };
    json!({
        "name": skill.name,
        "description": skill.description,
        "path": skill.path.as_str(),
        "source": skills::skill_source_label(&skill.source).to_lowercase(),
        "local_path": skill.local_path.display().to_string(),
        "automatic_enabled": automatic,
        "disable_model_invocation": skill.disable_model_invocation,
        "invocation_note": note,
        "shadowed_personal_path": skill.shadowed_personal_path.as_ref().map(|p| p.display().to_string()),
    })
}

fn skill_catalog_json(catalog: &SkillCatalog, policy: &str) -> serde_json::Value {
    json!({
        "instruction_policy": policy,
        "skills": catalog.skills.iter().map(|skill| skill_descriptor_json(skill, policy)).collect::<Vec<_>>(),
        "issues": catalog.issues,
        "truncated": catalog.truncated,
        "shadowed_names": catalog.shadowed_names,
    })
}

fn loaded_skill_json(skill: &LoadedSkill, policy: &str) -> serde_json::Value {
    json!({
        "descriptor": skill_descriptor_json(&skill.descriptor, policy),
        "text": skill.text,
    })
}

fn write_loaded_skill(output: &mut dyn Write, skill: &LoadedSkill, policy: &str) -> io::Result<()> {
    writeln!(output, "Skill: {}", terminal_text(&skill.descriptor.name))?;
    writeln!(
        output,
        "Description: {}",
        terminal_text(&skill.descriptor.description)
    )?;
    writeln!(
        output,
        "Source: {} · {}",
        skills::skill_source_label(&skill.descriptor.source),
        terminal_text(&skill.descriptor.local_path.display().to_string())
    )?;
    writeln!(
        output,
        "Automatic: {}",
        if skills::automatic_skill_enabled(
            policy,
            &skill.descriptor.source,
            skill.descriptor.disable_model_invocation,
        ) {
            "enabled under the current policy".to_owned()
        } else if skill.descriptor.disable_model_invocation {
            skills::manual_only_status(
                policy,
                &skill.descriptor.source,
                skill.descriptor.invocation_note.as_deref(),
            )
        } else {
            "off under the current policy; explicit use is available".to_owned()
        }
    )?;
    if let Some(path) = &skill.descriptor.shadowed_personal_path {
        writeln!(
            output,
            "Workspace takes precedence over Personal ({})",
            single_line_terminal_text(&path.display().to_string()),
        )?;
    }
    writeln!(
        output,
        "Relative path: {}",
        terminal_text(skill.descriptor.path.as_str())
    )?;
    writeln!(output, "Instructions:")?;
    write!(output, "{}", terminal_text(&skill.text))?;
    if !skill.text.ends_with('\n') {
        writeln!(output)?;
    }
    Ok(())
}

fn run_config(arguments: Vec<OsString>) -> ExitCode {
    match parse_config_arguments(arguments) {
        Ok(ConfigCommand::Show { config_path, json }) => {
            let shown = match show_config(&config_path) {
                Ok(shown) => shown,
                Err(error) => return config_command_error("config show", &config_path, &error),
            };
            let result = if json {
                let value: serde_json::Value = serde_json::from_str(&shown)
                    .expect("show_config returns a validated JSON document");
                write_json(&value)
            } else {
                let config = match read_product_config(&config_path) {
                    Ok(config) => config,
                    Err(exit) => return exit,
                };
                let mut output = io::stdout().lock();
                output
                    .write_all(terminal_text(&shown).as_bytes())
                    .and_then(|()| writeln!(output, "Rule and Skill loading status:"))
                    .and_then(|()| {
                        for line in skills::instruction_status_lines(&config.instruction_status()) {
                            writeln!(output, "  {line}")?;
                        }
                        Ok(())
                    })
            };
            output_result("config show", result)
        }
        Ok(ConfigCommand::Set {
            config_path,
            json,
            key,
            value,
        }) => {
            if let Err(error) = set_config(&config_path, &key, &value) {
                return config_command_error("config set", &config_path, &error);
            }
            write_config_update("config set", &key, json)
        }
        Ok(ConfigCommand::Unset {
            config_path,
            json,
            key,
        }) => {
            if let Err(error) = unset_config(&config_path, &key) {
                return config_command_error("config unset", &config_path, &error);
            }
            write_config_update("config unset", &key, json)
        }
        Err(message) => usage_error(&message),
    }
}

fn run_provider(arguments: Vec<OsString>) -> ExitCode {
    match parse_provider_arguments(arguments) {
        Ok(ProviderCommand::List { json }) => {
            let result = if json {
                write_json(&ProviderListOutput {
                    schema_version: SESSION_OUTPUT_SCHEMA_VERSION,
                    providers: PROVIDER_DEFINITIONS,
                })
            } else {
                write_provider_list()
            };
            output_result("provider list", result)
        }
        Ok(ProviderCommand::Models { config_path, json }) => {
            let config = match read_product_config(&config_path) {
                Ok(config) => config,
                Err(exit) => return exit,
            };
            let model = ConfiguredModelOutput::from(&config);
            let result = if json {
                write_json(&model)
            } else {
                write_configured_model(&model)
            };
            output_result("provider models", result)
        }
        Ok(ProviderCommand::Probe {
            config_path,
            json,
            extended,
        }) => {
            let config = match read_product_config(&config_path) {
                Ok(config) => config,
                Err(exit) => return exit,
            };
            if config.credential_required() && !config.credential_present() {
                return finish_provider_probe(
                    &verification_blocked_provider_probe(&config),
                    json,
                    Some("Provider credential is missing; no live request was sent"),
                );
            }
            let probe = if extended {
                codepursuit::probe_extended_provider
            } else {
                probe_configured_provider
            };
            match probe(&config) {
                Ok(report) => finish_provider_probe(&report, json, None),
                Err(ProductError::CredentialMissing) => finish_provider_probe(
                    &verification_blocked_provider_probe(&config),
                    json,
                    Some("Provider credential is missing; no live request was sent"),
                ),
                Err(ProductError::CredentialInvalid) => finish_provider_probe(
                    &verification_blocked_provider_probe(&config),
                    json,
                    Some("Provider credential is invalid; no live request was sent"),
                ),
                Err(error) => product_command_error("provider probe", &error),
            }
        }
        Err(message) => usage_error(&message),
    }
}

fn run_doctor(arguments: Vec<OsString>) -> ExitCode {
    let (config_path, json) = match parse_optional_config_json_arguments("doctor", arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let (config, _, _) = match selected_product_config(config_path) {
        Ok(selected) => selected,
        Err(exit) => return exit,
    };
    let report = DoctorReport::run(&config);
    let result = if json {
        write_json(&report)
    } else {
        write_doctor(&report)
    };
    if let Err(error) = result {
        return output_error("doctor", error);
    }
    if report.ready() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(4)
    }
}

fn run_checkpoint(arguments: Vec<OsString>) -> ExitCode {
    let (config_path, json, session_id) =
        match parse_session_read_arguments("checkpoint", arguments) {
            Ok(arguments) => arguments,
            Err(message) => return usage_error(&message),
        };
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let mut runtime = match config.open_existing_session(session_id.clone()) {
        Ok(runtime) => runtime,
        Err(error) => return product_command_error("checkpoint", &error),
    };
    let checkpoint_id = CheckpointId::new(format!(
        "{}:checkpoint:r{}",
        session_id.as_str(),
        runtime.projection().revision().0
    ))
    .expect("a Session ID and revision form a non-empty checkpoint ID");
    let checkpoint = match runtime.create_checkpoint(checkpoint_id) {
        Ok(checkpoint) => checkpoint,
        Err(error) => return command_error("checkpoint", &error),
    };
    let result = if json {
        write_json(&CheckpointOutput::from(&checkpoint))
    } else {
        write_checkpoint(&checkpoint)
    };
    output_result("checkpoint", result)
}

fn read_rewind_preview(
    config: &ProductConfig,
    arguments: &RewindArguments,
) -> Result<Option<(SqliteRuntimeJournal, RewindPlan)>, codepursuit::RewindError> {
    let journal =
        SqliteRuntimeJournal::open_read_only(config.database_path(), arguments.session_id.clone())?;
    let checkpoint = match &arguments.checkpoint_id {
        Some(id) => id.clone(),
        None => match journal.latest_checkpoint()? {
            Some(checkpoint) => checkpoint.checkpoint_id().clone(),
            None => return Ok(None),
        },
    };
    let primary = ManagedWorkspace::open(config.workspace_root(), config.workspace_id().clone())?;
    let linked = config
        .linked_workspace()
        .map(|(id, path)| ManagedWorkspace::open(path, id.clone()))
        .transpose()?;
    let roots: Vec<_> = std::iter::once(&primary).chain(linked.as_ref()).collect();
    let cas = sibling_cas_root(config.database_path());
    let plan =
        RewindPlan::for_session(config.database_path(), &journal, &checkpoint, &cas, &roots)?;
    Ok(Some((journal, plan)))
}

fn show_rewind_preview(arguments: &RewindArguments, plan: &RewindPlan) -> ExitCode {
    let previous = plan.existing_outcome();
    if let Err(error) = write_rewind(
        &arguments.session_id,
        plan,
        previous.as_ref(),
        arguments.json,
    ) {
        return output_error("rewind", error);
    }
    if previous
        .as_ref()
        .is_some_and(|result| result.state() != RewindState::Completed)
    {
        eprintln!(
            "codepursuit: rewind.recovery_required: check the existing child Session and the unresolved paths before continuing"
        );
        return ExitCode::from(4);
    }
    if !plan.can_apply() {
        eprintln!(
            "codepursuit: rewind.blocked: {} blocking conflict(s). This invocation made no changes.",
            plan.blockers().len()
        );
        return ExitCode::from(4);
    }
    if arguments.apply {
        eprintln!(
            "codepursuit: rewind.preview_required: review the current plan and pass --apply --confirm-scope {} to confirm it",
            plan.preview_id()
        );
        return ExitCode::from(4);
    }
    if !arguments.json && previous.is_none() {
        eprintln!(
            "codepursuit: dry-run only. To apply this preview, add --apply --confirm-scope {}",
            plan.preview_id()
        );
    }
    ExitCode::SUCCESS
}

fn run_rewind(arguments: Vec<OsString>) -> ExitCode {
    let arguments = match parse_rewind_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let config = match read_product_config(&arguments.config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let (journal, plan) = match read_rewind_preview(&config, &arguments) {
        Ok(Some(preview)) => preview,
        Ok(None) => {
            eprintln!(
                "codepursuit: rewind.action_required: Session has no checkpoint. Create one or pass --to"
            );
            return ExitCode::from(4);
        }
        Err(error) => return command_error("rewind", &error),
    };
    if let Some(id) = &arguments.copy_before {
        if io::stdout().is_terminal() {
            return usage_error("redirect --copy-before to a new private file");
        }
        let Some(reference) = plan.intervening_copy(id) else {
            eprintln!(
                "codepursuit: rewind.copy_unavailable: use a copy_before ID from this checkpoint's blocked preview"
            );
            return ExitCode::from(4);
        };
        return match journal.read_cas_blob(sibling_cas_root(config.database_path()), reference) {
            Ok(bytes) => {
                let mut output = io::stdout().lock();
                output_result(
                    "rewind",
                    output.write_all(&bytes).and_then(|()| output.flush()),
                )
            }
            Err(error) => command_error("rewind", &error),
        };
    }
    drop(journal);
    if !arguments.apply
        || !plan.can_apply()
        || arguments.confirm_scope.as_deref() != Some(plan.preview_id())
    {
        return show_rewind_preview(&arguments, &plan);
    }
    let outcome = if let Some(previous) = plan.existing_outcome() {
        previous
    } else {
        let runtime = match config.open_existing_session(arguments.session_id.clone()) {
            Ok(runtime) => runtime,
            Err(error) => return product_command_error("rewind", &error),
        };
        match runtime.apply_reviewed_rewind(&plan) {
            Ok(outcome) => outcome,
            Err(codepursuit::RewindError::PreviewChanged(current)) => {
                return show_rewind_preview(&arguments, &current);
            }
            Err(error) => return command_error("rewind", &error),
        }
    };
    if let Err(error) = write_rewind(&arguments.session_id, &plan, Some(&outcome), arguments.json) {
        return output_error("rewind", error);
    }
    match outcome.state() {
        RewindState::Completed => ExitCode::SUCCESS,
        RewindState::Conflict | RewindState::RecoveryRequired => ExitCode::from(4),
    }
}

fn run_resume(arguments: Vec<OsString>) -> ExitCode {
    let ResumeArguments {
        config_path,
        json,
        session_id,
        all,
    } = match parse_resume_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    let mut input = io::stdin();
    let terminal = input.is_terminal();
    let selectable = terminal && io::stdout().is_terminal() && !json;
    if all && !selectable {
        return usage_error("resume --all requires terminal stdin and stdout");
    }
    if session_id.is_none() && !selectable {
        return usage_error(if json {
            "resume --json requires one session"
        } else {
            "resume requires one session when stdin or stdout is not a terminal"
        });
    }
    let (config, config_path, config_source, session_id) = if all {
        let catalog = match project_catalog::ProjectPickerCatalog::discover() {
            Ok(catalog) => catalog,
            Err(error) => return command_error("resume project selection", &error),
        };
        if let Err(error) = catalog.write_issues() {
            return output_error("resume project selection", error);
        }
        let discovery_issues = catalog.issue_strings();
        match catalog.select() {
            Ok(project_catalog::ProjectSelection::Selected(selected)) => (
                selected.config,
                selected.config_path,
                ConfigSelectionSource::ProjectCatalog,
                selected.session_id,
            ),
            Ok(project_catalog::ProjectSelection::Cancelled) => return ExitCode::SUCCESS,
            Ok(project_catalog::ProjectSelection::Empty { issues }) => {
                for issue in issues {
                    if !discovery_issues.contains(&issue) {
                        eprintln!("codepursuit: project discovery: {}", terminal_text(&issue));
                    }
                }
                eprintln!("codepursuit: resume --all has no Sessions to select");
                return ExitCode::from(4);
            }
            Err(error) => return output_error("resume project selection", error),
        }
    } else {
        let (config, config_path, config_source) = match selected_product_config(config_path) {
            Ok(selected) => selected,
            Err(exit) => return exit,
        };
        let session_id = match session_id {
            Some(session_id) => session_id,
            None => {
                match codepursuit::select_session(config.database_path(), config.session_id()) {
                    Ok(Some(session_id)) => session_id,
                    Ok(None) => return ExitCode::SUCCESS,
                    Err(error) => return output_error("resume session selection", error),
                }
            }
        };
        (config, config_path, config_source, session_id)
    };
    let prompt = if terminal && !json {
        None
    } else if terminal {
        return usage_error("resume --json requires input on non-terminal stdin");
    } else {
        match read_prompt(&mut input) {
            Ok(prompt) if !prompt.trim().is_empty() => Some(prompt),
            Ok(_) => return usage_error("resume requires input when stdin is not a terminal"),
            Err(message) => {
                eprintln!("codepursuit: {}", terminal_text(&message));
                return ExitCode::from(2);
            }
        }
    };
    let (disclosure, model_settings_source) =
        match observed_invocation_disclosure(&config, &session_id) {
            Ok(disclosure) => disclosure,
            Err(exit) => return exit,
        };
    let invocation = match local_invocation_context(
        config_path.clone(),
        config_source,
        model_settings_source,
        &config,
        &disclosure,
    ) {
        Ok(invocation) => invocation,
        Err(error) => return command_error("resolve Workspace root for display", &error),
    };
    write_invocation_disclosure(&disclosure, &invocation);
    let (preflight, session) = match config.prepare_resume(&session_id) {
        Ok(preflight) => preflight,
        Err(error) => return product_command_error("resume preflight", &error),
    };
    write_resume_preflight(&preflight);
    if !preflight.is_compatible() {
        eprintln!(
            "codepursuit: resume.incompatible_drift: current Provider, configuration, or Workspace root does not match the durable Session. Restore the original settings to resume. A new Session starts without the old conversation and private Provider continuation data."
        );
        if preflight.provider_target() == ResumeBindingStatus::Matched
            && preflight.configuration() == ResumeBindingStatus::Changed
            && preflight.workspace_root() == ResumeBindingStatus::Matched
        {
            eprintln!(
                "codepursuit: if only MCP settings changed, repair this Session with `codepursuit mcp reload --config <config.json> {}`; selected config: {} (other configuration drift is rejected)",
                terminal_text(session_id.as_str()),
                terminal_text(&config_path.display().to_string())
            );
        }
        return ExitCode::from(4);
    }
    if let Some(issue) = resume_credential_issue(&preflight) {
        eprintln!("codepursuit: {issue}");
        return ExitCode::from(4);
    }
    let product = match open_product(config, ProductStart::Existing(session)) {
        Ok(product) => product,
        Err(exit) => return exit,
    };
    if selectable {
        return serve_product_tui(product, &disclosure, &invocation, false);
    }
    serve_product_cli(
        product,
        input,
        ProductCliInput {
            prompt,
            attachments: Vec::new(),
            invocation: CliInvocation::Session,
        },
        terminal && !json,
        json,
        Some(invocation.config_display),
    )
}

fn reject_run_input(json: bool, message: &str) -> ExitCode {
    if json && let Err(error) = write_json(&codepursuit::RunInputFailure::invalid_prompt(message)) {
        return command_error("write run result", &error);
    }
    eprintln!("codepursuit: {}", terminal_text(message));
    ExitCode::from(2)
}

fn run_cli(arguments: Vec<OsString>) -> ExitCode {
    let RunArguments {
        config_path,
        json,
        prompt: argument_prompt,
        attachments,
        attach_stdin,
    } = match parse_run_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(RunArgumentError::Usage(message)) => return run_usage_error(&message),
        Err(RunArgumentError::PromptTooLarge { json }) => {
            return reject_run_input(json, PROMPT_TOO_LARGE);
        }
    };
    let mut input = io::stdin();
    let terminal = input.is_terminal();
    let stdin_material = if attach_stdin {
        match read_stdin_material(&mut input, terminal) {
            Ok(text) => Some(text),
            Err(message) => return reject_run_input(json, &message),
        }
    } else {
        None
    };
    let (config, config_path, config_source) = match selected_product_config(config_path) {
        Ok(selected) => selected,
        Err(exit) => return exit,
    };
    let prompt = match argument_prompt {
        Some(prompt) => Some(prompt),
        None if terminal && !json => None,
        None if terminal => return run_usage_error("run --json requires a prompt"),
        None => match read_prompt(&mut input) {
            Ok(prompt) if !prompt.trim().is_empty() => Some(prompt),
            Ok(_) => return run_usage_error("run requires a prompt when stdin is not a terminal"),
            Err(message) => return reject_run_input(json, &message),
        },
    };
    if prompt
        .as_ref()
        .is_some_and(|prompt| prompt.trim().is_empty())
    {
        return run_usage_error("run prompt cannot be empty");
    }
    let (disclosure, model_settings_source) =
        match observed_invocation_disclosure(&config, config.session_id()) {
            Ok(disclosure) => disclosure,
            Err(exit) => return exit,
        };
    let invocation = match local_invocation_context(
        config_path,
        config_source,
        model_settings_source,
        &config,
        &disclosure,
    ) {
        Ok(invocation) => invocation,
        Err(error) => return command_error("resolve Workspace root for display", &error),
    };
    write_invocation_disclosure(&disclosure, &invocation);
    let product = match open_product(config, ProductStart::Configured) {
        Ok(product) => product,
        Err(exit) => return exit,
    };
    serve_product_cli(
        product,
        input,
        ProductCliInput {
            prompt,
            attachments,
            invocation: CliInvocation::Run { stdin_material },
        },
        terminal && !json,
        json,
        Some(invocation.config_display),
    )
}

struct ProductCliInput {
    prompt: Option<String>,
    attachments: Vec<codepursuit_core::InputAttachmentPath>,
    invocation: CliInvocation,
}

fn serve_product_cli(
    mut product: Product,
    input: io::Stdin,
    initial: ProductCliInput,
    interactive: bool,
    json: bool,
    local_config_display: Option<LocalConfigDisplay>,
) -> ExitCode {
    let ProductCliInput {
        prompt,
        attachments,
        invocation,
    } = initial;
    let interactive_approval = product.interactive_approval();
    let mut output = io::stdout();
    let mut diagnostics = io::stderr();
    let input_echoes_to_diagnostics = interactive
        && prompt.is_none()
        && terminal_input_echoes_to_diagnostics(&input, &diagnostics);
    let options = CliOptions {
        prompt,
        attachments,
        interactive,
        input_echoes_to_diagnostics,
        json,
        interactive_approval,
        local_config_display,
    };
    let configuration_changed = |disclosure: &InvocationDisclosure,
                                 display: &LocalConfigDisplay| {
        write_invocation_disclosure(
            disclosure,
            &LocalInvocationContext {
                config_display: display.clone(),
                model_settings_source: ModelSettingsSource::Config,
            },
        );
    };
    let result = serve_configured_cli(
        &mut product,
        io::BufReader::new(input),
        &mut output,
        &mut diagnostics,
        options,
        invocation,
        configuration_changed,
    );
    match result {
        Ok(exit) => run_exit_code(exit),
        Err(error) => {
            let _ = output.flush();
            let _ = diagnostics.flush();
            session_io_error("CLI", error)
        }
    }
}

fn session_io_error(client: &str, error: io::Error) -> ExitCode {
    eprintln!(
        "codepursuit: {client} I/O failed: {}",
        terminal_text(&error.to_string())
    );
    if error.kind() == io::ErrorKind::BrokenPipe {
        let hint = if chinese_ui() {
            "本轮可能已保存。重试前请核对原输入和本轮状态。"
        } else {
            "The turn may already be saved. Check the original input and turn state before retrying."
        };
        eprintln!("{hint}\n  codepursuit inspect --config CONFIG --json SESSION_ID");
    }
    ExitCode::from(3)
}

fn terminal_input_echoes_to_diagnostics(input: &io::Stdin, diagnostics: &io::Stderr) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;

        if !input.is_terminal() || !diagnostics.is_terminal() {
            return false;
        }
        let Ok(input_stat) = rustix::fs::fstat(input.as_fd()) else {
            return false;
        };
        let Ok(diagnostics_stat) = rustix::fs::fstat(diagnostics.as_fd()) else {
            return false;
        };
        if input_stat.st_dev != diagnostics_stat.st_dev
            || input_stat.st_ino != diagnostics_stat.st_ino
        {
            return false;
        }
        rustix::termios::tcgetattr(input.as_fd()).is_ok_and(|settings| {
            settings
                .local_modes
                .contains(rustix::termios::LocalModes::ECHO)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (input, diagnostics);
        false
    }
}

fn run_new(arguments: Vec<OsString>) -> ExitCode {
    let (explicit_config_path, cli) = match parse_new_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(message) => return usage_error(&message),
    };
    if !io::stdin().is_terminal() || (!cli && !io::stdout().is_terminal()) {
        return usage_error("new requires terminal stdin; the TUI also requires terminal stdout");
    }
    let (config, config_path, config_source) = match selected_product_config(explicit_config_path) {
        Ok(selected) => selected,
        Err(exit) => return exit,
    };
    let mut disclosure = config.invocation_disclosure();
    disclosure.sandbox.observed = observe_strong_sandbox(&config);
    let invocation = match local_invocation_context(
        config_path,
        config_source,
        ModelSettingsSource::Config,
        &config,
        &disclosure,
    ) {
        Ok(invocation) => invocation,
        Err(error) => return command_error("resolve Workspace root for display", &error),
    };
    let default_id = config.session_id().clone();
    let mut product = match open_product(config, ProductStart::New) {
        Ok(product) => product,
        Err(exit) => {
            write_invocation_disclosure(&disclosure, &invocation);
            return exit;
        }
    };
    let session_id = product.parts_mut().0.projection().session_id();
    let id = single_line_terminal_text(session_id.as_str());
    let path = invocation
        .config_display
        .config_path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .and_then(|path| shlex::try_quote(path).ok());
    match path {
        Some(path) if session_id == &default_id => eprintln!(
            "New Session: {id} (default). Continue with `codepursuit run --config {path}`."
        ),
        Some(path) => eprintln!(
            "New Session: {id}. Default Session unchanged. Resume with `codepursuit resume --config {path} {id}`."
        ),
        None => eprintln!("New Session: {id}. Use resume with this configuration and Session ID."),
    }
    if cli {
        write_invocation_disclosure(&disclosure, &invocation);
        serve_product_cli(
            product,
            io::stdin(),
            ProductCliInput {
                prompt: None,
                attachments: Vec::new(),
                invocation: CliInvocation::Session,
            },
            true,
            false,
            Some(invocation.config_display),
        )
    } else {
        serve_product_tui(product, &disclosure, &invocation, true)
    }
}

fn run_tui(arguments: Vec<OsString>) -> ExitCode {
    let explicit_config_path = match parse_tui_arguments(arguments) {
        Ok(path) => path,
        Err(message) => return usage_error(&message),
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return usage_error(
            "tui requires terminal stdin and stdout; use `codepursuit run` otherwise",
        );
    }
    let (config, config_path, config_source) = match selected_product_config(explicit_config_path) {
        Ok(selected) => selected,
        Err(exit) => return exit,
    };
    let session_id = config.session_id().clone();
    let (disclosure, model_settings_source) =
        match observed_invocation_disclosure(&config, &session_id) {
            Ok(disclosure) => disclosure,
            Err(exit) => return exit,
        };
    let invocation = match local_invocation_context(
        config_path,
        config_source,
        model_settings_source,
        &config,
        &disclosure,
    ) {
        Ok(invocation) => invocation,
        Err(error) => return command_error("resolve Workspace root for display", &error),
    };
    let product = match open_product(config, ProductStart::Configured) {
        Ok(product) => product,
        Err(exit) => {
            write_invocation_disclosure(&disclosure, &invocation);
            return exit;
        }
    };
    serve_product_tui(product, &disclosure, &invocation, true)
}

fn tui_loopback_notice(disclosure: &InvocationDisclosure) -> Option<String> {
    tui_provider_disclosure_notice(
        &disclosure.provider.origin,
        disclosure.provider.transport,
        disclosure.provider.data_scope,
    )
}

fn tui_provider_disclosure_notice(
    origin: &str,
    transport: &str,
    data_scope: &str,
) -> Option<String> {
    if transport != "loopback_http" {
        return None;
    }

    let (data_scope, additional_scope) = match data_scope {
        "conversation_and_workspace_context" => ("conversation and Workspace context", None),
        "conversation_workspace_context_and_configured_reference_contents" => (
            "conversation and Workspace context",
            Some("configured reference contents"),
        ),
        other => (other, None),
    };
    let mut notice = format!(
        "Loopback HTTP service: {origin}\nNo TLS · no authentication\nData sent: {data_scope}"
    );
    if let Some(additional_scope) = additional_scope {
        notice.push_str(&format!("\nAdditional data sent: {additional_scope}"));
    }
    Some(notice)
}

fn serve_product_tui(
    mut product: Product,
    disclosure: &InvocationDisclosure,
    invocation: &LocalInvocationContext,
    mut write_fallback_disclosure: bool,
) -> ExitCode {
    let mut disclosure = disclosure.clone();
    let mut invocation = invocation.clone();
    let mut drafts = TuiDraftCache::default();
    let mut notice = tui_loopback_notice(&disclosure);
    loop {
        disclosure.workspace.root = invocation.config_display.workspace_root.clone();
        let interactive_approval = product.interactive_approval();
        let tui_notifications = product.tui_notifications();
        let result = {
            let (runtime, provider, _) = product.parts_mut();
            serve_tui(
                runtime,
                provider,
                interactive_approval,
                tui_notifications,
                &disclosure,
                &invocation.config_display,
                &mut drafts,
                select_running_project_session,
                notice.take(),
            )
        };
        let session_id = product.parts_mut().0.projection().session_id().clone();
        match result {
            Ok(TuiOutcome::ConfigurationChanged(prepared)) => {
                let codepursuit::PreparedConfiguration {
                    product: next,
                    display,
                    disclosure: next_disclosure,
                } = *prepared;
                product = next;
                disclosure = next_disclosure;
                invocation = LocalInvocationContext {
                    config_display: display,
                    model_settings_source: ModelSettingsSource::Config,
                };
                let adopted = format!(
                    "Configuration adopted in new Session {}.",
                    product.parts_mut().0.projection().session_id().as_str()
                );
                notice = Some(match tui_loopback_notice(&disclosure) {
                    Some(loopback) => format!("{adopted}\n{loopback}"),
                    None => adopted,
                });
                write_fallback_disclosure = true;
            }
            Ok(TuiOutcome::SwitchProject(selected)) => {
                let target_path = selected.config_path.clone();
                let target_session = selected.session_id.clone();
                let original_path = invocation.config_display.config_path.clone();
                let original_source = invocation.config_display.config_source.clone();
                drop(product);
                match open_tui_project(*selected) {
                    Ok((next, next_disclosure, next_invocation)) => {
                        product = next;
                        disclosure = next_disclosure;
                        invocation = next_invocation;
                        notice = tui_loopback_notice(&disclosure);
                        write_fallback_disclosure = true;
                    }
                    Err(target_error) => {
                        let reopened = read_config(&original_path)
                            .and_then(|text| {
                                ProductConfig::from_json(&text).map_err(|error| error.to_string())
                            })
                            .and_then(|config| {
                                check_tui_resume_preflight(&config, &session_id)?;
                                open_tui_project(SelectedProjectSession {
                                    config_path: original_path.clone(),
                                    config,
                                    session_id: session_id.clone(),
                                })
                            });
                        match reopened {
                            Ok((original, original_disclosure, mut original_invocation)) => {
                                original_invocation.config_display.config_source = original_source;
                                product = original;
                                disclosure = original_disclosure;
                                invocation = original_invocation;
                                let switch_notice = format!(
                                    "Project switch failed; reopened original task: {target_error}"
                                );
                                notice = Some(match tui_loopback_notice(&disclosure) {
                                    Some(disclosure_notice) => {
                                        format!("{disclosure_notice}\n{switch_notice}")
                                    }
                                    None => switch_notice,
                                });
                            }
                            Err(original_error) => {
                                eprintln!(
                                    "codepursuit: tui.project_transition_failed: target config={} Session={}: {}; original config={} Session={}: {}; resume with `codepursuit resume --config {} {}` or inspect with `codepursuit inspect --config {} {}`; inspect the target with `codepursuit inspect --config {} {}`",
                                    terminal_text(&target_path.display().to_string()),
                                    terminal_text(target_session.as_str()),
                                    terminal_text(&target_error),
                                    terminal_text(&original_path.display().to_string()),
                                    terminal_text(session_id.as_str()),
                                    terminal_text(&original_error),
                                    terminal_text(&original_path.display().to_string()),
                                    terminal_text(session_id.as_str()),
                                    terminal_text(&original_path.display().to_string()),
                                    terminal_text(session_id.as_str()),
                                    terminal_text(&target_path.display().to_string()),
                                    terminal_text(target_session.as_str())
                                );
                                return ExitCode::from(3);
                            }
                        }
                    }
                }
            }
            Ok(TuiOutcome::Exit(RunExit::ActionRequired)) => {
                if codepursuit::runtime_snapshot(product.parts_mut().0.projection())
                    .turn
                    .is_some_and(|turn| !turn.pending_approvals.is_empty())
                {
                    let next = if disclosure.approval_policy == "external" {
                        "Reopen it with the external Headless controller."
                    } else {
                        "Reopen it with an authorized controller to review the request."
                    };
                    eprintln!(
                        "codepursuit: tui.action_required: Session {} still has a pending approval. {next}",
                        terminal_text(session_id.as_str())
                    );
                    return ExitCode::from(4);
                }
                eprintln!(
                    "codepursuit: tui.action_required: inspect with `codepursuit inspect --config {} {}` or export with `codepursuit export --config {} {}`; if the Turn is RecoveryRequired and a checkpoint exists, review a dry-run `codepursuit rewind` before passing `--apply --confirm-scope <preview-id>`; managed rewind does not undo unmanaged or external effects",
                    terminal_text(&invocation.config_display.config_path.display().to_string()),
                    terminal_text(session_id.as_str()),
                    terminal_text(&invocation.config_display.config_path.display().to_string()),
                    terminal_text(session_id.as_str()),
                );
                return ExitCode::from(4);
            }
            Ok(TuiOutcome::Exit(exit)) => return run_exit_code(exit),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                eprintln!(
                    "codepursuit: tui.terminal_unavailable: {}; terminal restored, continuing with the line interface",
                    terminal_text(&error.to_string())
                );
                if write_fallback_disclosure {
                    write_invocation_disclosure(&disclosure, &invocation);
                }
                return serve_product_cli(
                    product,
                    io::stdin(),
                    ProductCliInput {
                        prompt: None,
                        attachments: Vec::new(),
                        invocation: CliInvocation::Session,
                    },
                    true,
                    false,
                    Some(invocation.config_display.clone()),
                );
            }
            Err(error) => {
                eprintln!(
                    "codepursuit: TUI I/O failed: {}",
                    terminal_text(&error.to_string())
                );
                return ExitCode::from(3);
            }
        }
    }
}

fn select_running_project_session(
    current_database: (u64, u64),
    current_session: &SessionId,
) -> Result<Option<SelectedProjectSession>, String> {
    let catalog =
        project_catalog::ProjectPickerCatalog::discover().map_err(|error| error.to_string())?;
    let selected = match catalog.select().map_err(|error| error.to_string())? {
        project_catalog::ProjectSelection::Selected(selected) => Some(*selected),
        project_catalog::ProjectSelection::Cancelled => None,
        project_catalog::ProjectSelection::Empty { issues } => {
            return Err(if issues.is_empty() {
                "No discovered Workspace Sessions are available.".to_owned()
            } else {
                "No Sessions are available; discovery is incomplete. Run `codepursuit sessions list --all` for discovery issues.".to_owned()
            });
        }
    };
    if let Some(selected) = &selected {
        let metadata = std::fs::metadata(selected.config.database_path())
            .map_err(|error| error.to_string())?;
        if current_database != (metadata.dev(), metadata.ino())
            || current_session != &selected.session_id
        {
            check_tui_resume_preflight(&selected.config, &selected.session_id)?;
        }
    }
    Ok(selected)
}

fn resume_credential_issue(preflight: &ResumePreflight) -> Option<&'static str> {
    if preflight.credential_ready() {
        None
    } else if preflight.credential_present() {
        Some(
            "resume.credential_invalid: Provider credential has an invalid format. Correct the configured environment variable and restart CodePursuit.",
        )
    } else {
        Some(
            "resume.credential_missing: Provider credential is missing. Set the configured environment variable and restart CodePursuit.",
        )
    }
}

fn check_tui_resume_preflight(
    config: &ProductConfig,
    session_id: &SessionId,
) -> Result<(), String> {
    let preflight = config
        .resume_preflight(session_id)
        .map_err(|error| format!("{}: {error}", error.code()))?;
    if !preflight.is_compatible() {
        return Err("resume.incompatible_drift: current Provider, configuration, or Workspace root does not match the durable Session. Restore the original settings to resume. A new Session starts without the old conversation and private Provider continuation data.".to_owned());
    }
    if let Some(issue) = resume_credential_issue(&preflight) {
        return Err(issue.to_owned());
    }
    Ok(())
}

fn open_tui_project(
    selected: SelectedProjectSession,
) -> Result<(Product, InvocationDisclosure, LocalInvocationContext), String> {
    let (disclosure, model_source) =
        observed_invocation_disclosure(&selected.config, &selected.session_id).map_err(|_| {
            "Could not read selected Session model settings or disclosure".to_owned()
        })?;
    let invocation = local_invocation_context(
        selected.config_path,
        ConfigSelectionSource::ProjectCatalog,
        model_source,
        &selected.config,
        &disclosure,
    )
    .map_err(|error| format!("Could not resolve selected Workspace root for display: {error}"))?;
    let product = try_open_product(
        selected.config,
        ProductStart::Existing(selected.session_id.into()),
    )
    .map_err(|(_, message)| message)?;
    Ok((product, disclosure, invocation))
}

struct HeadlessArguments {
    config_path: PathBuf,
    session_id: Option<SessionId>,
    local_approvals: bool,
}

fn parse_headless_arguments(arguments: Vec<OsString>) -> Result<HeadlessArguments, String> {
    let mut config_path = None;
    let mut session_id = None;
    let mut local_approvals = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--session" {
            if session_id.is_some() {
                return Err("headless accepts --session once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "headless --session requires one existing Session ID".to_owned())?
                .into_string()
                .map_err(|_| "headless Session ID is not UTF-8".to_owned())?;
            session_id = Some(
                SessionId::new(value)
                    .map_err(|_| "headless Session ID must not be empty".to_owned())?,
            );
        } else if argument == "--local-approvals" {
            if local_approvals {
                return Err("headless accepts --local-approvals once".to_owned());
            }
            local_approvals = true;
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown headless option {}",
                display_argument(&argument)
            ));
        } else if config_path.is_some() {
            return Err("headless accepts exactly one config path".to_owned());
        } else {
            config_path = Some(PathBuf::from(argument));
        }
    }
    Ok(HeadlessArguments {
        config_path: config_path.ok_or_else(|| "headless requires one config path".to_owned())?,
        session_id,
        local_approvals,
    })
}

fn run_headless(arguments: HeadlessArguments) -> ExitCode {
    let HeadlessArguments {
        config_path,
        session_id: requested_session_id,
        local_approvals,
    } = arguments;
    let config = match read_product_config(&config_path) {
        Ok(config) => config,
        Err(exit) => return exit,
    };
    let approval_policy = config.invocation_disclosure().approval_policy;
    if local_approvals && !matches!(approval_policy, "ask" | "auto" | "interactive") {
        return usage_error(
            "headless --local-approvals requires approval_policy ask, auto, or interactive; external and full are not supported",
        );
    }
    let explicit_session = requested_session_id.is_some();
    let session_id = requested_session_id.unwrap_or_else(|| config.session_id().clone());
    if explicit_session && !config.database_path().exists() {
        eprintln!(
            "codepursuit: headless.session_not_found: --session requires an existing Session in the configured database"
        );
        return ExitCode::from(4);
    }
    let (mut disclosure, _) = match observed_invocation_disclosure(&config, &session_id) {
        Ok(disclosure) => disclosure,
        Err(exit) => return exit,
    };
    if local_approvals {
        if !matches!(disclosure.approval_policy, "ask" | "auto" | "interactive") {
            return usage_error(
                "headless --local-approvals requires the selected Session approval policy to be ask, auto, or interactive",
            );
        }
        disclosure.approval_authority = Some("local");
    }
    let cursor = if config.database_path().exists() || explicit_session {
        match SqliteRuntimeJournal::open_read_only(config.database_path(), session_id.clone()) {
            Ok(journal) => journal.last_event_sequence(),
            Err(error) => return command_error("headless disclosure", &error),
        }
    } else {
        EventSequence(0)
    };
    let mut output = io::stdout();
    let disclosure_jsonl =
        match invocation_disclosure_jsonl(session_id.clone(), cursor, &disclosure) {
            Ok(disclosure) => disclosure,
            Err(error) => {
                eprintln!(
                    "codepursuit: headless disclosure failed: {}",
                    terminal_text(&error.to_string())
                );
                return ExitCode::from(3);
            }
        };
    if let Err(error) = output
        .write_all(disclosure_jsonl.as_bytes())
        .and_then(|()| output.flush())
    {
        eprintln!(
            "codepursuit: headless disclosure failed: {}",
            terminal_text(&error.to_string())
        );
        return ExitCode::from(3);
    }
    let start = if explicit_session {
        ProductStart::Existing(session_id.into())
    } else {
        ProductStart::Configured
    };
    let mut product = match open_product(config, start) {
        Ok(product) => product,
        Err(exit) => return exit,
    };
    let input = io::BufReader::new(io::stdin());
    let (runtime, provider, approval_binding) = product.parts_mut();
    let result = if local_approvals {
        serve_headless_with_local_approvals(runtime, provider, input, &mut output)
    } else {
        match approval_binding {
            Some(binding) => {
                serve_headless_with_approval_binding(runtime, provider, input, &mut output, binding)
            }
            None => serve_headless(runtime, provider, input, &mut output),
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = output.flush();
            session_io_error("headless", error)
        }
    }
}

fn read_product_config(config_path: &Path) -> Result<ProductConfig, ExitCode> {
    let config = read_config(config_path).map_err(|message| {
        eprintln!("codepursuit: {}", terminal_text(&message));
        ExitCode::from(2)
    })?;
    parse_product_config(&config).map_err(|message| {
        eprintln!("codepursuit: {}", terminal_text(&message));
        ExitCode::from(2)
    })
}

fn parse_product_config(contents: &str) -> Result<ProductConfig, String> {
    ProductConfig::from_json(contents).map_err(|error| format!("{}: {}", error.code(), error))
}

fn selected_product_config(
    explicit_path: Option<PathBuf>,
) -> Result<(ProductConfig, PathBuf, ConfigSelectionSource), ExitCode> {
    match explicit_path {
        Some(path) => {
            let path = if path.is_absolute() {
                path
            } else {
                match std::env::current_dir() {
                    Ok(directory) => directory.join(path),
                    Err(error) => {
                        eprintln!(
                            "codepursuit: cannot resolve config path from invocation directory: {error}"
                        );
                        return Err(ExitCode::from(2));
                    }
                }
            };
            let config = read_product_config(&path)?;
            Ok((config, path, ConfigSelectionSource::Explicit))
        }
        None => match default_config::find_for_current_workspace() {
            Ok((path, config)) => {
                eprintln!(
                    "codepursuit: config {}",
                    terminal_text(&path.display().to_string())
                );
                Ok((config, path, ConfigSelectionSource::NearestWorkspace))
            }
            Err(error) => {
                eprintln!("codepursuit: {}", terminal_text(&error));
                Err(ExitCode::from(2))
            }
        },
    }
}

enum ProductStart {
    Configured,
    Existing(codepursuit_storage::JournalOpen),
    New,
}

fn open_product(config: ProductConfig, start: ProductStart) -> Result<Product, ExitCode> {
    try_open_product(config, start).map_err(|(exit, message)| {
        eprintln!("codepursuit: {}", terminal_text(&message));
        exit
    })
}

fn with_startup_interrupt<T>(
    operation: impl FnOnce(ProcessCancellation) -> T,
) -> io::Result<(T, bool)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    // Restricted hosts can deny the socket send needed to close a signal iterator.
    // Disconnecting this channel wakes the watcher without socket I/O.
    let interrupted = Arc::new(AtomicBool::new(false));
    let signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&interrupted))?;
    let result = std::thread::scope(|scope| {
        let cancellation = ProcessCancellation::from_signal_flag(Arc::clone(&interrupted));
        let token = cancellation.clone();
        let (finished, stop) = mpsc::channel::<()>();
        scope.spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(Duration::from_millis(10))
            {
                if token.is_cancelled() {
                    token.cancel();
                    break;
                }
            }
        });
        let result = operation(cancellation);
        drop(finished);
        result
    });
    signal_hook::low_level::unregister(signal);
    // A fast open can finish before the watcher checks SIGINT for the first time.
    Ok((result, interrupted.load(Ordering::Acquire)))
}

fn try_open_product(
    config: ProductConfig,
    start: ProductStart,
) -> Result<Product, (ExitCode, String)> {
    let creating = matches!(start, ProductStart::New);
    let (result, interrupted) = with_startup_interrupt(|cancellation| {
        let loading = |server: &str| {
            eprintln!("codepursuit: loading {server} (shared 30s startup limit; Ctrl+C cancels)");
        };
        match start {
            ProductStart::Existing(session) => {
                Product::open_existing(config, session, cancellation, loading)
            }
            ProductStart::Configured => Product::open_or_create(config, cancellation, loading),
            ProductStart::New => Product::create_new(config, cancellation, loading),
        }
    })
    .map_err(|error| {
        (
            ExitCode::from(3),
            format!("startup signal handler failed: {error}"),
        )
    })?;
    let result = result.and_then(|mut product| {
        if !interrupted {
            return Ok(product);
        }
        let cancelled = ProductError::StartupCancelled;
        if creating {
            return Err(ProductError::NewSession {
                session_id: product.parts_mut().0.projection().session_id().clone(),
                source: Box::new(cancelled),
            });
        }
        Err(cancelled)
    });
    result.map_err(|error| {
        (
            product_open_exit_code(&error),
            format!("{}: {error}", error.code()),
        )
    })
}

fn run_exit_code(exit: RunExit) -> ExitCode {
    match exit {
        RunExit::Success => ExitCode::SUCCESS,
        RunExit::ActionRequired => ExitCode::from(4),
        RunExit::Failed => ExitCode::from(3),
        RunExit::Interrupted => ExitCode::from(130),
    }
}

fn read_config(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|error| format!("cannot read config: {error}"))?;
    let mut bytes = Vec::with_capacity(MAX_CONFIG_BYTES + 1);
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read config: {error}"))?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err("config exceeds the 128 KiB limit".to_owned());
    }
    String::from_utf8(bytes).map_err(|_| "config is not UTF-8".to_owned())
}

fn read_prompt(input: &mut dyn Read) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(MAX_PROMPT_BYTES + 1);
    input
        .take((MAX_PROMPT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read prompt: {error}"))?;
    if bytes.len() > MAX_PROMPT_BYTES {
        return Err(PROMPT_TOO_LARGE.to_owned());
    }
    String::from_utf8(bytes).map_err(|_| "prompt is not UTF-8".to_owned())
}

fn read_stdin_material(input: &mut dyn Read, terminal: bool) -> Result<String, String> {
    if terminal {
        return Err("run --attach-stdin requires non-terminal stdin".to_owned());
    }
    let maximum = codepursuit_core::MAX_INPUT_MATERIAL_BYTES;
    let mut bytes = Vec::new();
    input
        .take((maximum + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read stdin material: {error}"))?;
    if bytes.len() > maximum {
        return Err("stdin material exceeds the 8 MiB limit".to_owned());
    }
    if bytes.is_empty() || bytes.contains(&0) {
        return Err("stdin material must be nonempty and contain no NUL".to_owned());
    }
    String::from_utf8(bytes).map_err(|_| "stdin material is not UTF-8".to_owned())
}

struct RunArguments {
    config_path: Option<PathBuf>,
    json: bool,
    prompt: Option<String>,
    attachments: Vec<codepursuit_core::InputAttachmentPath>,
    attach_stdin: bool,
}

struct ChangesArguments {
    config_path: PathBuf,
    scope: ChangeScope,
    path: Option<String>,
    history: bool,
    coding: Option<native_data::CodingSelection>,
    check_files: Option<FileCheckSelection>,
    workspace_id: Option<WorkspaceId>,
    json: bool,
    session_id: Option<SessionId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileCheckSelection {
    Latest,
    Exact(ModelAttemptId, EffectId),
    List,
}

fn parse_changes_arguments(arguments: Vec<OsString>) -> Result<ChangesArguments, String> {
    let mut config_path = None;
    let mut scope = ChangeScope::Worktree;
    let mut scope_selected = false;
    let mut path = None;
    let mut history = false;
    let mut coding = native_data::CodingOptions::default();
    let mut check_files = false;
    let mut list_checks = false;
    let mut attempt_id = None;
    let mut effect_id = None;
    let mut workspace_id = None;
    let mut json = false;
    let mut session_id = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err("changes accepts --json once".to_owned());
            }
            json = true;
        } else if argument == "--history" {
            if history {
                return Err("changes accepts --history once".to_owned());
            }
            history = true;
        } else if argument == "--coding" || argument == "--mutation" || argument == "--save" {
            coding.parse(&argument, &mut arguments)?;
        } else if argument == "--check-files" {
            if check_files {
                return Err("changes accepts --check-files once".to_owned());
            }
            check_files = true;
        } else if argument == "--list" {
            if list_checks {
                return Err("changes accepts --list once".to_owned());
            }
            list_checks = true;
        } else if argument == "--attempt" {
            if attempt_id.is_some() {
                return Err("changes accepts --attempt once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "changes --attempt requires one ID".to_owned())?
                .into_string()
                .map_err(|_| "changes attempt ID is not UTF-8".to_owned())?;
            if value.starts_with('-') {
                return Err("changes --attempt requires one ID".to_owned());
            }
            attempt_id = Some(
                ModelAttemptId::new(value)
                    .map_err(|_| "changes --attempt requires one ID".to_owned())?,
            );
        } else if argument == "--effect" {
            if effect_id.is_some() {
                return Err("changes accepts --effect once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "changes --effect requires one ID".to_owned())?
                .into_string()
                .map_err(|_| "changes effect ID is not UTF-8".to_owned())?;
            if value.starts_with('-') {
                return Err("changes --effect requires one ID".to_owned());
            }
            effect_id = Some(
                EffectId::new(value).map_err(|_| "changes --effect requires one ID".to_owned())?,
            );
        } else if argument == "--workspace" {
            if workspace_id.is_some() {
                return Err("changes accepts --workspace once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "changes --workspace requires one Workspace ID".to_owned())?
                .into_string()
                .map_err(|_| "changes Workspace ID is not UTF-8".to_owned())?;
            workspace_id = Some(
                WorkspaceId::new(value)
                    .map_err(|_| "changes --workspace requires one Workspace ID".to_owned())?,
            );
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err("changes accepts --config once".to_owned());
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| "changes --config requires one path".to_owned())?
                    .into(),
            );
        } else if argument == "--staged" {
            if scope_selected {
                return Err("changes accepts only one of --staged or --base".to_owned());
            }
            scope = ChangeScope::Staged;
            scope_selected = true;
        } else if argument == "--base" {
            if scope_selected {
                return Err("changes accepts only one of --staged or --base".to_owned());
            }
            let base = arguments
                .next()
                .ok_or_else(|| "changes --base requires one ref".to_owned())?
                .into_string()
                .map_err(|_| "changes base ref is not UTF-8".to_owned())?;
            if base.is_empty() {
                return Err("changes --base requires a non-empty ref".to_owned());
            }
            scope = ChangeScope::Base(base);
            scope_selected = true;
        } else if argument == "--path" {
            if path.is_some() {
                return Err("changes accepts --path once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "changes --path requires one Workspace-relative path".to_owned())?
                .into_string()
                .map_err(|_| "changes path is not UTF-8".to_owned())?;
            if value.is_empty() {
                return Err("changes --path requires a non-empty path".to_owned());
            }
            path = Some(value);
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown changes option {}",
                display_argument(&argument)
            ));
        } else if session_id.is_some() {
            return Err("changes accepts at most one session".to_owned());
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "changes session is not UTF-8".to_owned())?;
            session_id = Some(
                SessionId::new(value)
                    .map_err(|_| "changes session must not be empty".to_owned())?,
            );
        }
    }
    let coding = coding.finish(history, workspace_id.is_some(), path.is_some())?;
    if history && path.is_none() && coding.is_none() {
        return Err("changes --history requires --path <workspace-file>".to_owned());
    }
    if history && scope_selected {
        return Err("changes --history cannot be combined with --base or --staged".to_owned());
    }
    if (list_checks || attempt_id.is_some() || effect_id.is_some()) && !check_files {
        return Err("changes --list, --attempt and --effect require --check-files".to_owned());
    }
    let check_files = if check_files {
        if history || scope_selected || path.is_some() || workspace_id.is_some() {
            return Err("changes --check-files cannot be combined with --history, --workspace, --path, --staged or --base".to_owned());
        }
        Some(match (list_checks, attempt_id, effect_id) {
            (false, None, None) => FileCheckSelection::Latest,
            (true, None, None) => FileCheckSelection::List,
            (false, Some(attempt), Some(effect)) => FileCheckSelection::Exact(attempt, effect),
            _ => {
                return Err(
                    "changes --check-files accepts --list or both --attempt and --effect"
                        .to_owned(),
                );
            }
        })
    } else {
        None
    };
    Ok(ChangesArguments {
        config_path: config_path.ok_or_else(|| "changes requires --config <path>".to_owned())?,
        scope,
        path,
        history,
        coding,
        check_files,
        workspace_id,
        json,
        session_id,
    })
}

#[derive(Debug)]
enum RunArgumentError {
    Usage(String),
    PromptTooLarge { json: bool },
}

fn parse_run_arguments(arguments: Vec<OsString>) -> Result<RunArguments, RunArgumentError> {
    let parsed = parse_run_options(arguments).map_err(RunArgumentError::Usage)?;
    if parsed
        .prompt
        .as_ref()
        .is_some_and(|prompt| prompt.len() > MAX_PROMPT_BYTES)
    {
        return Err(RunArgumentError::PromptTooLarge { json: parsed.json });
    }
    Ok(parsed)
}

fn parse_run_options(arguments: Vec<OsString>) -> Result<RunArguments, String> {
    let mut config_path = None;
    let mut json = false;
    let mut prompt = None;
    let mut attachments = Vec::new();
    let mut attach_stdin = false;
    let mut positional_only = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if !positional_only && argument == "--" {
            positional_only = true;
        } else if !positional_only && argument == "--attach-stdin" {
            if attach_stdin {
                return Err("run accepts --attach-stdin once".to_owned());
            }
            attach_stdin = true;
        } else if !positional_only && argument == "--attach" {
            let path = arguments
                .next()
                .ok_or_else(|| "run --attach requires a file path".to_owned())?
                .into_string()
                .map_err(|_| "attachment path is not UTF-8".to_owned())?;
            attachments.push(
                codepursuit::parse_attachment_path(&path)
                    .map_err(|error| format!("invalid attachment path: {error}"))?,
            );
        } else if !positional_only && argument == "--json" {
            if json {
                return Err("run accepts --json once".to_owned());
            }
            json = true;
        } else if !positional_only && argument == "--config" {
            if config_path.is_some() {
                return Err("run accepts --config once".to_owned());
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| "run --config requires one path".to_owned())?
                    .into(),
            );
        } else if !positional_only && argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown run option {}",
                display_argument(&argument)
            ));
        } else if prompt.is_some() {
            return Err("run accepts at most one prompt argument".to_owned());
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "run prompt is not UTF-8".to_owned())?;
            prompt = Some(value);
        }
    }
    if attach_stdin
        && prompt
            .as_ref()
            .is_none_or(|prompt| prompt.trim().is_empty())
    {
        return Err("run --attach-stdin requires a nonempty positional prompt".to_owned());
    }
    Ok(RunArguments {
        config_path,
        json,
        prompt,
        attachments,
        attach_stdin,
    })
}

fn parse_new_arguments(arguments: Vec<OsString>) -> Result<(Option<PathBuf>, bool), String> {
    let mut arguments = arguments.into_iter();
    let mut config_path = None;
    let mut cli = false;
    while let Some(argument) = arguments.next() {
        if argument == "--config" && config_path.is_none() {
            config_path = Some(PathBuf::from(
                arguments.next().ok_or("new --config requires one path")?,
            ));
        } else if argument == "--cli" && !cli {
            cli = true;
        } else {
            return Err("new accepts --config <path> and --cli once each".to_owned());
        }
    }
    Ok((config_path, cli))
}

fn parse_tui_arguments(arguments: Vec<OsString>) -> Result<Option<PathBuf>, String> {
    let mut arguments = arguments.into_iter();
    let Some(argument) = arguments.next() else {
        return Ok(None);
    };
    if argument != "--config" {
        return Err("tui requires --config <path>".to_owned());
    }
    let path = arguments
        .next()
        .ok_or_else(|| "tui --config requires one path".to_owned())?;
    if arguments.next().is_some() {
        return Err("tui accepts only --config <path>".to_owned());
    }
    Ok(Some(path.into()))
}

enum SessionsCommand {
    List {
        config_path: PathBuf,
        json: bool,
    },
    ListAll {
        json: bool,
    },
    Show {
        config_path: PathBuf,
        json: bool,
        session_id: SessionId,
    },
    Delete {
        config_path: PathBuf,
        json: bool,
        request: SessionDeleteRequest,
    },
}

enum ProviderCommand {
    List {
        json: bool,
    },
    Models {
        config_path: PathBuf,
        json: bool,
    },
    Probe {
        config_path: PathBuf,
        json: bool,
        extended: bool,
    },
}

fn parse_mcp_auth_arguments(
    arguments: Vec<OsString>,
) -> Result<(McpAuthCommand, PathBuf, Option<String>), String> {
    let mut arguments = arguments.into_iter();
    let command = arguments
        .next()
        .ok_or_else(|| "mcp requires `login`, `logout`, or `status`".to_owned())?
        .into_string()
        .map_err(|_| "mcp command is not UTF-8".to_owned())?;
    let command = match command.as_str() {
        "login" => McpAuthCommand::Login,
        "logout" => McpAuthCommand::Logout,
        "status" => McpAuthCommand::Status,
        _ => return Err(format!("unknown mcp command {}", terminal_text(&command))),
    };
    let command_name = match command {
        McpAuthCommand::Login => "mcp login",
        McpAuthCommand::Logout => "mcp logout",
        McpAuthCommand::Status => "mcp status",
    };
    let mut config_path = None;
    let mut server_id = None;
    while let Some(argument) = arguments.next() {
        if argument == "--config" {
            if config_path.is_some() {
                return Err(format!("{command_name} accepts --config once"));
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| format!("{command_name} --config requires one path"))?
                    .into(),
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown {command_name} option {}",
                display_argument(&argument)
            ));
        } else if server_id.is_some() {
            return Err(format!("{command_name} accepts at most one server id"));
        } else {
            let value = argument
                .into_string()
                .map_err(|_| format!("{command_name} server id is not UTF-8"))?;
            if value.is_empty() {
                return Err(format!("{command_name} server id must not be empty"));
            }
            server_id = Some(value);
        }
    }
    let config_path =
        config_path.ok_or_else(|| format!("{command_name} requires --config <path>"))?;
    if command != McpAuthCommand::Status && server_id.is_none() {
        return Err(format!("{command_name} requires one server id"));
    }
    Ok((command, config_path, server_id))
}

fn parse_mcp_reload_arguments(arguments: Vec<OsString>) -> Result<(PathBuf, SessionId), String> {
    let mut config_path = None;
    let mut session_id = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--config" {
            if config_path.is_some() {
                return Err("mcp reload accepts --config once".to_owned());
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| "mcp reload --config requires one path".to_owned())?
                    .into(),
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown mcp reload option {}",
                display_argument(&argument)
            ));
        } else if session_id.is_some() {
            return Err("mcp reload accepts one Session ID".to_owned());
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "mcp reload Session ID is not UTF-8".to_owned())?;
            session_id = Some(
                SessionId::new(value).map_err(|_| "mcp reload Session ID is invalid".to_owned())?,
            );
        }
    }
    let config_path =
        config_path.ok_or_else(|| "mcp reload requires --config <path>".to_owned())?;
    let session_id = session_id.ok_or_else(|| "mcp reload requires one Session ID".to_owned())?;
    Ok((config_path, session_id))
}

enum SkillsCommand {
    List {
        config_path: PathBuf,
        json: bool,
    },
    Show {
        config_path: PathBuf,
        json: bool,
        name: String,
    },
    Import {
        config_path: PathBuf,
        request: SkillImportRequest,
        apply: Option<String>,
        json: bool,
    },
}

fn parse_skills_arguments(arguments: Vec<OsString>) -> Result<SkillsCommand, String> {
    let mut arguments = arguments.into_iter();
    let command = arguments
        .next()
        .ok_or_else(|| "skills requires `list`, `show`, or `import`".to_owned())?;
    let command = command
        .into_string()
        .map_err(|_| "skills command is not UTF-8".to_owned())?;
    if command == "import" {
        return parse_skill_import_arguments(arguments);
    }
    if !matches!(command.as_str(), "list" | "show") {
        return Err(format!(
            "unknown skills command {}",
            terminal_text(&command)
        ));
    }
    let command_name = format!("skills {command}");
    let mut config_path = None;
    let mut json = false;
    let mut name = None;
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err(format!("{command_name} accepts --json once"));
            }
            json = true;
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err(format!("{command_name} accepts --config once"));
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| format!("{command_name} --config requires one path"))?
                    .into(),
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown {command_name} option {}",
                display_argument(&argument)
            ));
        } else if name.is_some() {
            return Err(format!("{command_name} accepts exactly one name"));
        } else {
            let value = argument
                .into_string()
                .map_err(|_| format!("{command_name} name is not UTF-8"))?;
            if value.is_empty() {
                return Err(format!("{command_name} name must not be empty"));
            }
            name = Some(value);
        }
    }
    let config_path =
        config_path.ok_or_else(|| format!("{command_name} requires --config <path>"))?;
    match command.as_str() {
        "list" => {
            if name.is_some() {
                return Err("skills list accepts no name argument".to_owned());
            }
            Ok(SkillsCommand::List { config_path, json })
        }
        "show" => Ok(SkillsCommand::Show {
            config_path,
            json,
            name: name.ok_or_else(|| "skills show requires one name".to_owned())?,
        }),
        _ => unreachable!("skills command was validated before parsing options"),
    }
}

fn parse_skill_import_arguments(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<SkillsCommand, String> {
    let mut config = None;
    let mut format = None;
    let mut source = None;
    let mut name = None;
    let mut target = None;
    let mut description = None;
    let mut apply = None;
    let mut json = false;

    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err("skills import accepts --json once".to_owned());
            }
            json = true;
            continue;
        }

        let (option, slot) = if argument == "--config" {
            ("--config", &mut config)
        } else if argument == "--format" {
            ("--format", &mut format)
        } else if argument == "--source" {
            ("--source", &mut source)
        } else if argument == "--name" {
            ("--name", &mut name)
        } else if argument == "--target" {
            ("--target", &mut target)
        } else if argument == "--description" {
            ("--description", &mut description)
        } else if argument == "--apply" {
            ("--apply", &mut apply)
        } else {
            return Err(format!(
                "unexpected skills import argument {}",
                display_argument(&argument)
            ));
        };
        if slot.is_some() {
            return Err(format!("skills import accepts {option} once"));
        }
        let value = arguments
            .next()
            .ok_or_else(|| format!("skills import {option} requires one value"))?;
        if (value.is_empty() && !matches!(option, "--name" | "--description"))
            || (option != "--description"
                && matches!(
                    value.to_str(),
                    Some(
                        "--config"
                            | "--format"
                            | "--source"
                            | "--name"
                            | "--target"
                            | "--description"
                            | "--apply"
                            | "--json"
                    )
                ))
        {
            return Err(format!("skills import {option} requires one value"));
        }
        *slot = Some(value);
    }

    let required = |value: Option<OsString>, option: &str| {
        value.ok_or_else(|| format!("skills import requires {option}"))
    };
    let text = |value: OsString, option: &str| {
        value
            .into_string()
            .map_err(|_| format!("skills import {option} is not UTF-8"))
    };
    let config_path = PathBuf::from(required(config, "--config <path>")?);
    let format = match text(
        required(format, "--format <opencode-command|skill-directory>")?,
        "--format",
    )?
    .as_str()
    {
        "opencode-command" => SkillImportFormat::OpencodeCommand,
        "skill-directory" => SkillImportFormat::SkillDirectory,
        value => {
            return Err(format!(
                "skills import --format must be opencode-command or skill-directory, got {value}"
            ));
        }
    };
    let source = PathBuf::from(required(source, "--source <file|directory>")?);
    let name = text(required(name, "--name <name>")?, "--name")?;
    let target = match text(
        required(target, "--target <personal|workspace>")?,
        "--target",
    )?
    .as_str()
    {
        "personal" => SkillImportTarget::Personal,
        "workspace" => SkillImportTarget::Workspace,
        value => {
            return Err(format!(
                "skills import --target must be personal or workspace, got {value}"
            ));
        }
    };
    let description = description
        .map(|value| text(value, "--description"))
        .transpose()?;
    let apply = apply.map(|value| text(value, "--apply")).transpose()?;
    Ok(SkillsCommand::Import {
        config_path,
        request: SkillImportRequest {
            format,
            source,
            name,
            target,
            description,
        },
        apply,
        json,
    })
}

enum ConfigCommand {
    Show {
        config_path: PathBuf,
        json: bool,
    },
    Set {
        config_path: PathBuf,
        json: bool,
        key: String,
        value: String,
    },
    Unset {
        config_path: PathBuf,
        json: bool,
        key: String,
    },
}

fn parse_config_arguments(arguments: Vec<OsString>) -> Result<ConfigCommand, String> {
    let mut arguments = arguments.into_iter();
    match arguments.next() {
        Some(command) if command == "show" => {
            let (config_path, json) =
                parse_config_json_arguments("config show", arguments.collect())?;
            Ok(ConfigCommand::Show { config_path, json })
        }
        Some(command) if command == "set" => {
            let (config_path, json, values) =
                parse_config_edit_arguments("config set", arguments.collect())?;
            let [key, value] = values.as_slice() else {
                return Err("config set requires one key and one value".to_owned());
            };
            Ok(ConfigCommand::Set {
                config_path,
                json,
                key: key.clone(),
                value: value.clone(),
            })
        }
        Some(command) if command == "unset" => {
            let (config_path, json, values) =
                parse_config_edit_arguments("config unset", arguments.collect())?;
            let [key] = values.as_slice() else {
                return Err("config unset requires one key".to_owned());
            };
            Ok(ConfigCommand::Unset {
                config_path,
                json,
                key: key.clone(),
            })
        }
        Some(command) => Err(format!(
            "unknown config command {}",
            display_argument(&command)
        )),
        None => Err("config requires `show`, `set`, or `unset`".to_owned()),
    }
}

fn parse_config_edit_arguments(
    command: &str,
    arguments: Vec<OsString>,
) -> Result<(PathBuf, bool, Vec<String>), String> {
    let mut config_path = None;
    let mut json = false;
    let mut values = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err(format!("{command} accepts --json once"));
            }
            json = true;
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err(format!("{command} accepts --config once"));
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| format!("{command} --config requires one path"))?
                    .into(),
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown {command} option {}",
                display_argument(&argument)
            ));
        } else {
            values.push(
                argument
                    .into_string()
                    .map_err(|_| format!("{command} value is not UTF-8"))?,
            );
        }
    }
    Ok((
        config_path.ok_or_else(|| format!("{command} requires --config <path>"))?,
        json,
        values,
    ))
}

fn parse_provider_arguments(arguments: Vec<OsString>) -> Result<ProviderCommand, String> {
    let mut arguments = arguments.into_iter();
    match arguments.next() {
        Some(command) if command == "list" => {
            let mut json = false;
            for argument in arguments {
                if argument == "--json" && !json {
                    json = true;
                } else if argument == "--json" {
                    return Err("provider list accepts --json once".to_owned());
                } else {
                    return Err(format!(
                        "unknown provider list option {}",
                        display_argument(&argument)
                    ));
                }
            }
            Ok(ProviderCommand::List { json })
        }
        Some(command) if command == "models" => {
            let (config_path, json) =
                parse_config_json_arguments("provider models", arguments.collect())?;
            Ok(ProviderCommand::Models { config_path, json })
        }
        Some(command) if command == "probe" => {
            let mut extended = false;
            let (config_path, json) =
                parse_config_options("provider probe", arguments.collect(), Some(&mut extended))?;
            Ok(ProviderCommand::Probe {
                config_path: config_path.ok_or("provider probe requires --config <path>")?,
                json,
                extended,
            })
        }
        Some(command) => Err(format!(
            "unknown provider command {}",
            display_argument(&command)
        )),
        None => Err("provider requires `list`, `models`, or `probe`".to_owned()),
    }
}

fn parse_config_json_arguments(
    command: &str,
    arguments: Vec<OsString>,
) -> Result<(PathBuf, bool), String> {
    let (config_path, json) = parse_optional_config_json_arguments(command, arguments)?;
    config_path
        .map(|path| (path, json))
        .ok_or_else(|| format!("{command} requires --config <path>"))
}

fn parse_optional_config_json_arguments(
    command: &str,
    arguments: Vec<OsString>,
) -> Result<(Option<PathBuf>, bool), String> {
    parse_config_options(command, arguments, None)
}

fn parse_config_options(
    command: &str,
    arguments: Vec<OsString>,
    mut extended_probe: Option<&mut bool>,
) -> Result<(Option<PathBuf>, bool), String> {
    let mut config_path = None;
    let mut json = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--extended"
            && let Some(extended) = extended_probe.as_deref_mut()
        {
            if *extended {
                return Err(format!("{command} accepts --extended once"));
            }
            *extended = true;
        } else if argument == "--json" {
            if json {
                return Err(format!("{command} accepts --json once"));
            }
            json = true;
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err(format!("{command} accepts --config once"));
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| format!("{command} --config requires one path"))?
                    .into(),
            );
        } else {
            return Err(format!(
                "unknown {command} option {}",
                display_argument(&argument)
            ));
        }
    }
    Ok((config_path, json))
}

fn parse_sessions_arguments(arguments: Vec<OsString>) -> Result<SessionsCommand, String> {
    let mut arguments = arguments.into_iter();
    match arguments.next() {
        Some(command) if command == "list" => parse_sessions_list_arguments(arguments.collect()),
        Some(command) if command == "delete" => parse_session_delete_arguments(arguments.collect()),
        Some(command) if command == "show" => {
            let (config_path, json, session_id) =
                parse_session_read_arguments("sessions show", arguments.collect())?;
            Ok(SessionsCommand::Show {
                config_path,
                json,
                session_id,
            })
        }
        Some(command) => Err(format!(
            "unknown sessions command {}",
            display_argument(&command)
        )),
        None => Err("sessions requires `list`, `show`, or `delete`".to_owned()),
    }
}

fn parse_session_delete_arguments(arguments: Vec<OsString>) -> Result<SessionsCommand, String> {
    let mut config_path = None;
    let mut json = false;
    let mut mode = None;
    let mut session_id = None;
    let mut confirm_scope = None;
    let mut discard_unresolved = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--config" && config_path.is_none() {
            config_path = Some(PathBuf::from(
                arguments
                    .next()
                    .ok_or("sessions delete --config requires one path")?,
            ));
        } else if argument == "--json" && !json {
            json = true;
        } else if argument == "--preview" || argument == "--apply" || argument == "--retry" {
            if mode.is_some() {
                return Err(
                    "sessions delete requires exactly one of --preview, --apply, or --retry"
                        .to_owned(),
                );
            }
            mode = Some(argument);
        } else if argument == "--confirm-scope" && confirm_scope.is_none() {
            confirm_scope = Some(
                arguments
                    .next()
                    .ok_or("sessions delete --confirm-scope requires one token")?
                    .into_string()
                    .map_err(|_| "sessions delete scope token is not UTF-8")?,
            );
        } else if argument == "--discard-unresolved" && !discard_unresolved {
            discard_unresolved = true;
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown or repeated sessions delete option {}",
                display_argument(&argument)
            ));
        } else if session_id.is_some() {
            return Err("sessions delete accepts exactly one session".to_owned());
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "sessions delete Session ID is not UTF-8")?;
            session_id =
                Some(SessionId::new(value).map_err(|_| "sessions delete Session ID is invalid")?);
        }
    }
    let config_path = config_path.ok_or("sessions delete requires --config <path>")?;
    let mode = mode.ok_or("sessions delete requires --preview, --apply, or --retry")?;
    let request = if mode == "--retry" {
        if session_id.is_some() || confirm_scope.is_some() || discard_unresolved {
            return Err(
                "sessions delete --retry accepts no Session ID, scope token, or discard flag"
                    .to_owned(),
            );
        }
        SessionDeleteRequest::Retry
    } else {
        let session_id = session_id.ok_or("sessions delete requires one Session ID")?;
        if mode == "--apply" {
            SessionDeleteRequest::Apply {
                session_id,
                confirm_scope: confirm_scope.ok_or(
                    "sessions delete --apply requires --confirm-scope <token> from a preview",
                )?,
                discard_unresolved,
            }
        } else {
            if confirm_scope.is_some() || discard_unresolved {
                return Err(
                    "sessions delete --preview accepts no scope token or discard flag".to_owned(),
                );
            }
            SessionDeleteRequest::Preview { session_id }
        }
    };
    Ok(SessionsCommand::Delete {
        config_path,
        json,
        request,
    })
}

fn parse_sessions_list_arguments(arguments: Vec<OsString>) -> Result<SessionsCommand, String> {
    let mut config_path = None;
    let mut json = false;
    let mut all = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err("sessions list accepts --json once".to_owned());
            }
            json = true;
        } else if argument == "--all" {
            if all {
                return Err("sessions list accepts --all once".to_owned());
            }
            all = true;
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err("sessions list accepts --config once".to_owned());
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| "sessions list --config requires one path".to_owned())?
                    .into(),
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown sessions list option {}",
                display_argument(&argument)
            ));
        } else {
            return Err("sessions list accepts no session argument".to_owned());
        }
    }
    if all {
        if config_path.is_some() {
            return Err("sessions list --all cannot be combined with --config".to_owned());
        }
        return Ok(SessionsCommand::ListAll { json });
    }
    let config_path =
        config_path.ok_or_else(|| "sessions list requires --config <path> or --all".to_owned())?;
    Ok(SessionsCommand::List { config_path, json })
}

fn parse_session_read_arguments(
    command: &str,
    arguments: Vec<OsString>,
) -> Result<(PathBuf, bool, SessionId), String> {
    let (config_path, json, session) = parse_optional_session_arguments(command, arguments)?;
    let config_path = config_path.ok_or_else(|| format!("{command} requires --config <path>"))?;
    let session_id = session.ok_or_else(|| format!("{command} requires one session"))?;
    Ok((config_path, json, session_id))
}

enum InspectTarget {
    Session(SessionId),
    Research(SessionId),
    CodingChild(SessionId),
}

struct InspectArguments {
    config_path: PathBuf,
    json: bool,
    target: InspectTarget,
    usage: bool,
    prices: Option<PathBuf>,
}

fn parse_inspect_arguments(arguments: Vec<OsString>) -> Result<InspectArguments, String> {
    let command = "inspect";
    let mut config_path = None;
    let mut json = false;
    let mut usage = false;
    let mut prices = None;
    let mut session = None;
    let mut research = None;
    let mut coding = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err("inspect accepts --json once".to_owned());
            }
            json = true;
        } else if argument == "--usage" {
            if usage {
                return Err("inspect accepts --usage once".to_owned());
            }
            usage = true;
        } else if argument == "--prices" {
            if prices.is_some() {
                return Err("inspect accepts --prices once".to_owned());
            }
            prices =
                Some(PathBuf::from(arguments.next().ok_or_else(|| {
                    "inspect --prices requires one path".to_owned()
                })?));
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err("inspect accepts --config once".to_owned());
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| "inspect --config requires one path".to_owned())?
                    .into(),
            );
        } else if argument == "--research" {
            if research.is_some() {
                return Err("inspect accepts --research once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "inspect --research requires one session".to_owned())?;
            research = Some(parse_research_session_id(value)?);
        } else if argument == "--coding" {
            if coding.is_some() {
                return Err("inspect accepts --coding once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "inspect --coding requires one session".to_owned())?;
            coding = Some(parse_coding_child_session_id(value)?);
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown {command} option {}",
                display_argument(&argument)
            ));
        } else if session.is_some() {
            return Err("inspect accepts exactly one session".to_owned());
        } else if research.is_some() || coding.is_some() {
            return Err(
                "inspect accepts one target: <session>, --research <research-session-id>, or --coding <coding-session-id>".to_owned(),
            );
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "inspect session is not UTF-8".to_owned())?;
            session = Some(
                SessionId::new(value)
                    .map_err(|_| "inspect session must not be empty".to_owned())?,
            );
        }
    }
    let config_path = config_path.ok_or_else(|| "inspect requires --config <path>".to_owned())?;
    let target = match (session, research, coding) {
        (Some(session), None, None) => InspectTarget::Session(session),
        (None, Some(research), None) => InspectTarget::Research(research),
        (None, None, Some(coding)) => InspectTarget::CodingChild(coding),
        (None, None, None) => return Err("inspect requires one session".to_owned()),
        _ => {
            return Err(
                "inspect accepts one target: <session>, --research <research-session-id>, or --coding <coding-session-id>".to_owned(),
            );
        }
    };
    if prices.is_some() && !usage {
        return Err("inspect --prices requires --usage".to_owned());
    }
    Ok(InspectArguments {
        config_path,
        json,
        target,
        usage,
        prices,
    })
}

fn parse_research_session_id(argument: OsString) -> Result<SessionId, String> {
    let value = argument
        .into_string()
        .map_err(|_| "inspect research session is not UTF-8".to_owned())?;
    let Some(digest) = value.strip_prefix("research-") else {
        return Err(
            "inspect --research requires research-{64 lowercase hexadecimal characters}".to_owned(),
        );
    };
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(
            "inspect --research requires research-{64 lowercase hexadecimal characters}".to_owned(),
        );
    }
    SessionId::new(value)
        .map_err(|_| "inspect --research requires a canonical research Session ID".to_owned())
}

fn parse_coding_child_session_id(argument: OsString) -> Result<SessionId, String> {
    let value = argument
        .into_string()
        .map_err(|_| "inspect coding child session is not UTF-8".to_owned())?;
    let Some(identity) = value.strip_prefix("coding-") else {
        return Err(
            "inspect --coding requires coding-{24 lowercase hexadecimal characters}".to_owned(),
        );
    };
    if identity.len() != 24
        || !identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(
            "inspect --coding requires coding-{24 lowercase hexadecimal characters}".to_owned(),
        );
    }
    SessionId::new(value)
        .map_err(|_| "inspect --coding requires a canonical coding child Session ID".to_owned())
}

fn research_database_path(config: &ProductConfig, session_id: &SessionId) -> PathBuf {
    let digest = session_id
        .as_str()
        .strip_prefix("research-")
        .expect("research inspect target is canonical");
    config
        .child_database_root(codepursuit_storage::DeleteChildKind::Research)
        .join(format!("{digest}.db"))
}

fn coding_child_database_path(config: &ProductConfig, session_id: &SessionId) -> PathBuf {
    let identity = session_id
        .as_str()
        .strip_prefix("coding-")
        .expect("coding inspect target is canonical");
    config
        .child_database_root(codepursuit_storage::DeleteChildKind::Coding)
        .join(format!("{identity}.db"))
}

struct ResumeArguments {
    config_path: Option<PathBuf>,
    json: bool,
    session_id: Option<SessionId>,
    all: bool,
}

fn parse_resume_arguments(arguments: Vec<OsString>) -> Result<ResumeArguments, String> {
    let mut all = false;
    let mut local_arguments = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--all" {
            if all {
                return Err("resume accepts --all once".to_owned());
            }
            all = true;
        } else if argument == "--config" {
            local_arguments.push(argument);
            // A config path is a value, even when its spelling is `--all`.
            if let Some(path) = arguments.next() {
                local_arguments.push(path);
            }
        } else {
            local_arguments.push(argument);
        }
    }
    let (config_path, json, session_id) =
        parse_optional_session_arguments("resume", local_arguments)?;
    if all && (config_path.is_some() || json || session_id.is_some()) {
        return Err(
            "resume --all cannot be combined with --config, --json, or a session ID".to_owned(),
        );
    }
    Ok(ResumeArguments {
        config_path,
        json,
        session_id,
        all,
    })
}

fn parse_optional_session_arguments(
    command: &str,
    arguments: Vec<OsString>,
) -> Result<(Option<PathBuf>, bool, Option<SessionId>), String> {
    let mut config_path = None;
    let mut json = false;
    let mut session = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err(format!("{command} accepts --json once"));
            }
            json = true;
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err(format!("{command} accepts --config once"));
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| format!("{command} --config requires one path"))?
                    .into(),
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown {command} option {}",
                display_argument(&argument)
            ));
        } else if session.is_some() {
            return Err(format!("{command} accepts exactly one session"));
        } else {
            let value = argument
                .into_string()
                .map_err(|_| format!("{command} session is not UTF-8"))?;
            session = Some(
                SessionId::new(value)
                    .map_err(|_| format!("{command} session must not be empty"))?,
            );
        }
    }
    Ok((config_path, json, session))
}

struct RewindArguments {
    config_path: PathBuf,
    json: bool,
    apply: bool,
    confirm_scope: Option<String>,
    copy_before: Option<String>,
    session_id: SessionId,
    checkpoint_id: Option<CheckpointId>,
}

fn parse_rewind_arguments(arguments: Vec<OsString>) -> Result<RewindArguments, String> {
    let mut config_path = None;
    let mut json = false;
    let mut apply = false;
    let mut confirm_scope = None;
    let mut copy_before = None;
    let mut session = None;
    let mut checkpoint = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--json" {
            if json {
                return Err("rewind accepts --json once".to_owned());
            }
            json = true;
        } else if argument == "--apply" {
            if apply {
                return Err("rewind accepts --apply once".to_owned());
            }
            apply = true;
        } else if argument == "--confirm-scope" {
            if confirm_scope.is_some() {
                return Err("rewind accepts --confirm-scope once".to_owned());
            }
            confirm_scope = Some(
                arguments
                    .next()
                    .ok_or_else(|| "rewind --confirm-scope requires a preview ID".to_owned())?
                    .into_string()
                    .map_err(|_| "rewind preview ID is not UTF-8".to_owned())?,
            );
        } else if argument == "--copy-before" {
            if copy_before.is_some() {
                return Err("rewind accepts --copy-before once".to_owned());
            }
            copy_before = Some(
                arguments
                    .next()
                    .ok_or_else(|| "rewind --copy-before requires a copy ID".to_owned())?
                    .into_string()
                    .map_err(|_| "rewind copy ID is not UTF-8".to_owned())?,
            );
        } else if argument == "--config" {
            if config_path.is_some() {
                return Err("rewind accepts --config once".to_owned());
            }
            config_path = Some(
                arguments
                    .next()
                    .ok_or_else(|| "rewind --config requires one path".to_owned())?
                    .into(),
            );
        } else if argument == "--to" {
            if checkpoint.is_some() {
                return Err("rewind accepts --to once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "rewind --to requires one checkpoint".to_owned())?
                .into_string()
                .map_err(|_| "rewind checkpoint is not UTF-8".to_owned())?;
            checkpoint = Some(
                CheckpointId::new(value)
                    .map_err(|_| "rewind checkpoint must not be empty".to_owned())?,
            );
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown rewind option {}",
                display_argument(&argument)
            ));
        } else if session.is_some() {
            return Err("rewind accepts exactly one session".to_owned());
        } else {
            let value = argument
                .into_string()
                .map_err(|_| "rewind session is not UTF-8".to_owned())?;
            session = Some(
                SessionId::new(value).map_err(|_| "rewind session must not be empty".to_owned())?,
            );
        }
    }
    if confirm_scope.is_some() && !apply {
        return Err("rewind --confirm-scope requires --apply".to_owned());
    }
    if copy_before.is_some() && (apply || json) {
        return Err("rewind --copy-before cannot be combined with --apply or --json".to_owned());
    }
    Ok(RewindArguments {
        config_path: config_path.ok_or_else(|| "rewind requires --config <path>".to_owned())?,
        json,
        apply,
        confirm_scope,
        copy_before,
        session_id: session.ok_or_else(|| "rewind requires one session".to_owned())?,
        checkpoint_id: checkpoint,
    })
}

#[derive(Serialize)]
struct SessionListOutput<'a> {
    schema_version: u16,
    configured_session_id: &'a SessionId,
    sessions: Vec<SessionListEntryOutput<'a>>,
}

#[derive(Clone, Copy, Serialize)]
struct ProviderDefinition {
    kind: &'static str,
    api_surface: &'static str,
    model_discovery: &'static str,
    live_verification: &'static str,
    #[serde(skip)]
    setup: Option<setup::Preset>,
}

const PROVIDER_DEFINITIONS: [ProviderDefinition; 7] = [
    ProviderDefinition {
        kind: "openai",
        api_surface: "responses",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: Some(setup::Preset {
            origin: "https://api.openai.com",
            base_path: "/v1",
            revision: "responses-v1",
            credential_env: "OPENAI_API_KEY",
        }),
    },
    ProviderDefinition {
        kind: "anthropic",
        api_surface: "messages",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: Some(setup::Preset {
            origin: "https://api.anthropic.com",
            base_path: "/v1",
            revision: "2023-06-01",
            credential_env: "ANTHROPIC_API_KEY",
        }),
    },
    ProviderDefinition {
        kind: "gemini",
        api_surface: "generate_content",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: Some(setup::Preset {
            origin: "https://generativelanguage.googleapis.com",
            base_path: "/v1beta",
            revision: "v1beta",
            credential_env: "GEMINI_API_KEY",
        }),
    },
    ProviderDefinition {
        kind: "deepseek",
        api_surface: "chat_completions",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: Some(setup::Preset {
            origin: "https://api.deepseek.com",
            base_path: "/v1",
            revision: "chat-completions-v1",
            credential_env: "DEEPSEEK_API_KEY",
        }),
    },
    ProviderDefinition {
        kind: "zai",
        api_surface: "chat_completions",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: Some(setup::Preset {
            origin: "https://api.z.ai",
            base_path: "/api/paas/v4",
            revision: "chat-completions-v1",
            credential_env: "ZAI_API_KEY",
        }),
    },
    ProviderDefinition {
        kind: "kimi",
        api_surface: "chat_completions",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: Some(setup::Preset {
            origin: "https://api.moonshot.ai",
            base_path: "/v1",
            revision: "chat-completions-v1",
            credential_env: "MOONSHOT_API_KEY",
        }),
    },
    ProviderDefinition {
        kind: "custom",
        api_surface: "chat_completions",
        model_discovery: "on_request",
        live_verification: "not_run",
        setup: None,
    },
];

#[derive(Serialize)]
struct ProviderListOutput {
    schema_version: u16,
    providers: [ProviderDefinition; 7],
}

#[derive(Serialize)]
struct ConfiguredModelOutput<'a> {
    schema_version: u16,
    provider_kind: &'a str,
    api_surface: &'a str,
    api_revision: &'a str,
    model: &'a str,
    origin: &'a str,
    base_path: &'static str,
    destination_fingerprint: String,
    account_profile_identity: String,
    transport: &'static str,
    model_discovery: &'static str,
    capability_evidence: &'static str,
    credential_env: Option<&'a str>,
    credential_present: bool,
    credential_presence: &'static str,
    live_verification: &'static str,
}

impl<'a> From<&'a ProductConfig> for ConfiguredModelOutput<'a> {
    fn from(config: &'a ProductConfig) -> Self {
        let credential_presence = config.credential_presence();
        let target = config.provider_target();
        let identity = codepursuit::ProviderProbeTarget::from(target);
        Self {
            schema_version: SESSION_OUTPUT_SCHEMA_VERSION,
            provider_kind: target.provider_kind().as_str(),
            api_surface: target.api_surface().name(),
            api_revision: target.api_surface().revision(),
            model: target.model().as_str(),
            origin: target.endpoint().origin(),
            base_path: "<redacted>",
            destination_fingerprint: identity.destination_fingerprint,
            account_profile_identity: identity.account_profile_identity,
            transport: if config.credential_required() {
                "https_tls"
            } else {
                "loopback_http"
            },
            model_discovery: "not_requested",
            capability_evidence: "unknown",
            credential_env: config.credential_env(),
            credential_present: matches!(credential_presence, "present" | "invalid"),
            credential_presence,
            live_verification: "not_run",
        }
    }
}

#[derive(Serialize)]
struct SessionListEntryOutput<'a> {
    session_id: &'a SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    revision: Revision,
    cursor: EventSequence,
    lineage: Option<LineageOutput<'a>>,
}

impl<'a> From<&'a SessionCatalogEntry> for SessionListEntryOutput<'a> {
    fn from(entry: &'a SessionCatalogEntry) -> Self {
        Self {
            session_id: entry.session_id(),
            name: entry.name(),
            revision: entry.revision(),
            cursor: entry.cursor(),
            lineage: entry.lineage().map(LineageOutput::from),
        }
    }
}

#[derive(Serialize)]
struct SessionShowOutput<'a> {
    schema_version: u16,
    session_id: &'a SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    configured: bool,
    cursor: EventSequence,
    runtime: RuntimeSnapshot,
    lineage: Option<LineageOutput<'a>>,
}

#[derive(Serialize)]
struct LineageOutput<'a> {
    parent_session_id: &'a SessionId,
    parent_checkpoint_id: &'a CheckpointId,
}

impl<'a> From<&'a SessionLineage> for LineageOutput<'a> {
    fn from(lineage: &'a SessionLineage) -> Self {
        Self {
            parent_session_id: lineage.parent_session_id(),
            parent_checkpoint_id: lineage.parent_checkpoint_id(),
        }
    }
}

#[derive(Serialize)]
struct CheckpointOutput<'a> {
    schema_version: u16,
    checkpoint_id: &'a CheckpointId,
    session_id: &'a SessionId,
    revision: Revision,
    cursor: EventSequence,
    ledger_entries: u64,
    managed_mutations: u64,
    context_epoch: codepursuit_protocol::ContextEpoch,
    workspace_ids: Vec<&'a WorkspaceId>,
}

impl<'a> From<&'a Checkpoint> for CheckpointOutput<'a> {
    fn from(checkpoint: &'a Checkpoint) -> Self {
        Self {
            schema_version: CHECKPOINT_OUTPUT_SCHEMA_VERSION,
            checkpoint_id: checkpoint.checkpoint_id(),
            session_id: checkpoint.session_id(),
            revision: checkpoint.revision(),
            cursor: checkpoint.last_event_sequence(),
            ledger_entries: checkpoint.ledger_entry_count(),
            managed_mutations: checkpoint.managed_mutation_count(),
            context_epoch: checkpoint.context_epoch(),
            workspace_ids: checkpoint
                .workspaces()
                .iter()
                .map(|workspace| workspace.workspace_id())
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct RewindOutput<'a> {
    schema_version: u16,
    preview_id: &'a str,
    existing_child_session_id: Option<&'a SessionId>,
    completed_paths: Vec<codepursuit::RewindPath>,
    session_id: &'a SessionId,
    checkpoint_id: &'a CheckpointId,
    checkpoint_revision: Revision,
    managed_coverage: &'static str,
    unmanaged_workspace_coverage: &'static str,
    discarded_ledger_entries: u64,
    changes: Vec<RewindChangeOutput<'a>>,
    blockers: &'a [RewindBlocker],
    limitations: &'a [RewindLimitation],
    outcome: Option<RewindOutcomeOutput<'a>>,
}

impl<'a> RewindOutput<'a> {
    fn new(
        session_id: &'a SessionId,
        plan: &'a RewindPlan,
        outcome: Option<&'a RewindOutcome>,
    ) -> Self {
        Self {
            schema_version: REWIND_OUTPUT_SCHEMA_VERSION,
            preview_id: plan.preview_id(),
            existing_child_session_id: plan.existing_child_session_id(),
            completed_paths: plan.completed_paths(),
            session_id,
            checkpoint_id: plan.checkpoint().checkpoint_id(),
            checkpoint_revision: plan.checkpoint().revision(),
            managed_coverage: rewind_coverage(plan.coverage()),
            unmanaged_workspace_coverage: "not_enumerated",
            discarded_ledger_entries: plan.discarded_ledger_entries(),
            changes: plan
                .changes()
                .iter()
                .map(|change| RewindChangeOutput {
                    workspace_id: change.workspace_id(),
                    path: change.path(),
                    destination: change.destination(),
                    operation: change.operation().as_str(),
                    requires_reconciliation: change.requires_reconciliation(),
                })
                .collect(),
            blockers: plan.blockers(),
            limitations: plan.limitations(),
            outcome: outcome.map(RewindOutcomeOutput::from),
        }
    }
}

#[derive(Serialize)]
struct RewindChangeOutput<'a> {
    workspace_id: &'a WorkspaceId,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<&'a str>,
    operation: &'static str,
    requires_reconciliation: bool,
}

#[derive(Serialize)]
struct RewindOutcomeOutput<'a> {
    child_session_id: &'a SessionId,
    state: &'static str,
    managed_paths: usize,
    completed_paths: &'a [codepursuit::RewindPath],
    unresolved_paths: &'a [codepursuit::RewindPath],
}

impl<'a> From<&'a RewindOutcome> for RewindOutcomeOutput<'a> {
    fn from(outcome: &'a RewindOutcome) -> Self {
        Self {
            child_session_id: outcome.child_session_id(),
            state: rewind_state(outcome.state()),
            managed_paths: outcome.managed_paths(),
            completed_paths: outcome.completed_paths(),
            unresolved_paths: outcome.unresolved_paths(),
        }
    }
}

use codepursuit::session_description;

fn write_session_list(
    sessions: &[SessionCatalogEntry],
    configured_session_id: &SessionId,
) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(
        output,
        "SESSION\tREVISION\tCURSOR\tCONFIGURED\tPARENT\tDESCRIPTION"
    )?;
    for session in sessions {
        let parent = session
            .lineage()
            .map(|lineage| {
                format!(
                    "{}@{}",
                    single_line_terminal_text(lineage.parent_session_id().as_str()),
                    single_line_terminal_text(lineage.parent_checkpoint_id().as_str())
                )
            })
            .unwrap_or_else(|| "-".to_owned());
        writeln!(
            output,
            "{}\t{}\t{}\t{}\t{}\t{}",
            single_line_terminal_text(session.session_id().as_str()),
            session.revision().0,
            session.cursor().0,
            if session.session_id() == configured_session_id {
                "yes"
            } else {
                "no"
            },
            parent,
            session_description(session)
        )?;
    }
    Ok(())
}

fn write_provider_list() -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(
        output,
        "PROVIDER\tAPI SURFACE\tMODEL DISCOVERY\tLIVE VERIFICATION"
    )?;
    for provider in PROVIDER_DEFINITIONS {
        writeln!(
            output,
            "{}\t{}\t{}\t{}",
            provider.kind,
            provider.api_surface,
            provider.model_discovery,
            provider.live_verification
        )?;
    }
    Ok(())
}

fn write_configured_model(model: &ConfiguredModelOutput<'_>) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "Provider: {}", terminal_text(model.provider_kind))?;
    writeln!(
        output,
        "API surface: {} ({})",
        terminal_text(model.api_surface),
        single_line_terminal_text(model.api_revision)
    )?;
    writeln!(
        output,
        "Account: {}",
        single_line_terminal_text(&model.account_profile_identity)
    )?;
    writeln!(
        output,
        "Configured model: {}",
        single_line_terminal_text(model.model)
    )?;
    writeln!(
        output,
        "Model discovery: not requested; use /model in an interactive session"
    )?;
    writeln!(
        output,
        "Endpoint: {} ({})",
        terminal_text(model.origin),
        model.destination_fingerprint,
    )?;
    writeln!(
        output,
        "Transport: {}",
        if model.transport == "loopback_http" {
            "loopback HTTP (no TLS, no authentication)"
        } else {
            "HTTPS with TLS"
        }
    )?;
    writeln!(output, "Capability evidence: unknown")?;
    writeln!(output, "Live verification: not run")?;
    writeln!(
        output,
        "Credential source: {}",
        single_line_terminal_text(model.credential_env.unwrap_or("none"))
    )?;
    writeln!(
        output,
        "Credential: {}",
        match model.credential_presence {
            "not_required" => "not required",
            "invalid" => "invalid format",
            presence => presence,
        }
    )
}

fn observed_invocation_disclosure(
    config: &ProductConfig,
    session_id: &SessionId,
) -> Result<(InvocationDisclosure, ModelSettingsSource), ExitCode> {
    let mut disclosure = config.invocation_disclosure();
    let mut model_settings_source = ModelSettingsSource::Config;
    if config.database_path().exists() {
        let descriptor = SqliteRuntimeJournal::read_session_descriptor(
            config.database_path(),
            session_id.clone(),
        )
        .map_err(|error| command_error("session model settings", &error))?;
        disclosure.collaboration_mode = match descriptor.collaboration_mode() {
            codepursuit_storage::SessionCollaborationMode::Build => "build",
            codepursuit_storage::SessionCollaborationMode::Plan => "plan",
        };
        if descriptor
            .provider_target()
            .same_connection(config.provider_target())
        {
            model_settings_source = ModelSettingsSource::SessionDescriptor;
            disclosure.apply_session_model_settings(&descriptor);
        } else {
            model_settings_source = ModelSettingsSource::ConfigAfterConnectionMismatch;
        }
    }
    disclosure.sandbox.observed = observe_strong_sandbox(config);
    Ok((disclosure, model_settings_source))
}

fn write_invocation_disclosure(
    disclosure: &InvocationDisclosure,
    invocation: &LocalInvocationContext,
) {
    eprintln!(
        "Configuration: source={} path={}",
        terminal_text(&invocation.config_display.config_source),
        terminal_text(&invocation.config_display.config_path.display().to_string()),
    );
    let approval_scope = match disclosure.approval_policy {
        "ask" => "Workspace defaults; other authorized requests ask",
        "auto" => "Workspace defaults; eligible Host/web requests use bounded review",
        "full" => "authorized intents without prompting; default processes use Guarded Host",
        _ => "legacy policy; see config for its approval channel",
    };
    let thinking = match disclosure.provider.kind.as_str() {
        "anthropic" => disclosure
            .provider
            .anthropic_thinking
            .as_deref()
            .unwrap_or("default"),
        "gemini" => disclosure
            .provider
            .gemini_thinking
            .as_deref()
            .unwrap_or("native default (capability unknown)"),
        _ => "not_applicable",
    };
    let provider = &disclosure.provider;
    let processing = match (provider.kind.as_str(), provider.api_surface.as_str()) {
        ("anthropic", "messages") => format!(
            " requested_anthropic_speed={}",
            provider
                .anthropic_speed
                .as_deref()
                .unwrap_or("not specified")
        ),
        ("openai", "responses") => format!(
            " requested_service_tier={}",
            provider.service_tier.as_deref().unwrap_or("not specified")
        ),
        _ => String::new(),
    };
    eprintln!(
        "[invocation v{}] provider={} model={} model_source={} effort={} effort_source={} thinking={}{processing} collaboration_mode={} origin={} destination={}",
        disclosure.schema_version,
        terminal_text(&disclosure.provider.kind),
        terminal_text(&disclosure.provider.model),
        invocation.model_settings_source.label(),
        terminal_text(
            disclosure
                .provider
                .reasoning_effort
                .as_deref()
                .unwrap_or("default")
        ),
        invocation.model_settings_source.label(),
        terminal_text(thinking),
        terminal_text(disclosure.collaboration_mode),
        terminal_text(&disclosure.provider.origin),
        terminal_text(&disclosure.provider.destination_fingerprint),
    );
    if matches!(
        invocation.model_settings_source,
        ModelSettingsSource::ConfigAfterConnectionMismatch
    ) {
        eprintln!(
            "  Restore the original Provider connection to continue this Session. To use the new connection separately, run `codepursuit new --config CONFIG`."
        );
    }
    eprintln!(
        "  transport={} sends={} capability={} live_verification={} credential_source={} credential_env={} presence={} validation={} route=direct (no proxy or redirects)",
        if disclosure.provider.transport == "loopback_http" {
            "loopback_http (no TLS; no authentication)"
        } else {
            disclosure.provider.transport
        },
        disclosure.provider.data_scope,
        disclosure.provider.capability_evidence,
        disclosure.provider.live_verification,
        disclosure.credential.source,
        terminal_text(
            disclosure
                .credential
                .environment_variable
                .as_deref()
                .unwrap_or("none")
        ),
        disclosure.credential.presence,
        disclosure.credential.last_validation,
    );
    eprintln!(
        "  workspace={} root={} read={} managed_mutations={} process_mutations={} instructions={}/{} approval={} scope={}",
        terminal_text(disclosure.workspace.workspace_id.as_str()),
        terminal_text(
            &invocation
                .config_display
                .workspace_root
                .display()
                .to_string()
        ),
        disclosure.workspace.read_scope,
        disclosure.workspace.managed_mutation_scope,
        disclosure.workspace.process_mutation_scope,
        disclosure.workspace.instruction_policy,
        disclosure.workspace.instruction_trust,
        disclosure.approval_policy,
        approval_scope,
    );
    for (id, path) in &disclosure.workspace.reference_directories {
        eprintln!(
            "  reference={} host_path={} Strong_mount=/references/{} (read-only)",
            terminal_text(id),
            terminal_text(&path.display().to_string()),
            terminal_text(id),
        );
    }
    eprintln!(
        "  sandbox_required={} selected={} observed={} egress_scope={} expires_at_unix_ms={} status={}",
        disclosure.sandbox.required_for_process_tools,
        disclosure.sandbox.selected_policy,
        disclosure.sandbox.observed,
        disclosure.provider_egress.scope,
        disclosure.provider_egress.expires_at_unix_ms,
        disclosure.provider_egress.status,
    );
    for root in &disclosure.sandbox.read_only_toolchain_roots {
        eprintln!(
            "  process toolchain/cache (read-only in Strong): {}",
            terminal_text(&root.display().to_string())
        );
    }
}

fn write_provider_probe(report: &ProviderProbeReport) -> io::Result<()> {
    use codepursuit::ProviderProbeCheckStatus::{Failed, NotRun, Passed, Unsupported};

    let mut output = io::stdout().lock();
    writeln!(
        output,
        "Provider: {}",
        terminal_text(&report.target.provider_kind)
    )?;
    writeln!(
        output,
        "Endpoint: {} ({})",
        terminal_text(&report.target.origin),
        terminal_text(&report.target.destination_fingerprint)
    )?;
    writeln!(
        output,
        "Transport: {}",
        if report.target.origin.starts_with("http://") {
            "loopback HTTP (no TLS, no authentication)"
        } else {
            "HTTPS with TLS"
        }
    )?;
    writeln!(
        output,
        "API surface: {} ({})",
        terminal_text(&report.target.api_surface),
        single_line_terminal_text(&report.target.api_revision)
    )?;
    writeln!(
        output,
        "Account: {}",
        single_line_terminal_text(&report.target.account_profile_identity)
    )?;
    writeln!(
        output,
        "Model: {}",
        single_line_terminal_text(&report.target.model)
    )?;
    writeln!(output, "Evidence: {}", report.evidence_class.as_str())?;
    writeln!(
        output,
        "Verification: {} (basic checks only)",
        report.verification.as_str()
    )?;
    let count = |status| {
        report
            .checks
            .iter()
            .filter(|check| check.status == status)
            .count()
    };
    writeln!(
        output,
        "Checks: {} passed, {} failed, {} unsupported, {} not run",
        count(Passed),
        count(Failed),
        count(Unsupported),
        count(NotRun)
    )?;
    for check in &report.checks {
        write!(output, "{}\t{}", check.status.as_str(), check.name)?;
        if let Some(terminal) = check.terminal {
            write!(output, "\tterminal={}", terminal.as_str())?;
        }
        if let Some(class) = check.failure_class {
            write!(output, "\tfailure_class={}", class.as_str())?;
        }
        if check.provider_final_usage_observed {
            write!(output, "\tprovider_final_usage=yes")?;
        }
        if check.name == "cancellation"
            && check.status == Passed
            && check.terminal == Some(codepursuit::ProviderProbeTerminalOutcome::OutcomeUnknown)
        {
            write!(
                output,
                "\tlocal stream stopped, remote outcome and charges unknown"
            )?;
        }
        writeln!(output)?;
    }
    Ok(())
}

fn write_doctor(report: &DoctorReport) -> io::Result<()> {
    let mut output = io::stdout().lock();
    for check in report.checks() {
        writeln!(
            output,
            "{}\t{}\t{}",
            match check.status() {
                DoctorStatus::Pass => "PASS",
                DoctorStatus::Warning => "WARN",
                DoctorStatus::Fail => "FAIL",
            },
            check.code(),
            terminal_text(check.message())
        )?;
    }
    Ok(())
}

fn write_session_show(
    session_id: &SessionId,
    name: Option<&str>,
    snapshot: &RuntimeSnapshot,
    cursor: EventSequence,
    lineage: Option<&SessionLineage>,
    configured: bool,
) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "Session: {}", terminal_text(session_id.as_str()))?;
    if let Some(name) = name {
        writeln!(output, "Name: {}", single_line_terminal_text(name))?;
    }
    writeln!(
        output,
        "Configured: {}",
        if configured { "yes" } else { "no" }
    )?;
    writeln!(output, "Revision: {}", snapshot.revision.0)?;
    writeln!(output, "Cursor: {}", cursor.0)?;
    writeln!(output, "Context epoch: {}", snapshot.context_epoch.0)?;
    match snapshot.turn.as_ref() {
        Some(turn) => writeln!(
            output,
            "Turn: {} ({:?})",
            terminal_text(turn.turn_id.as_str()),
            turn.state
        )?,
        None => writeln!(output, "Turn: none")?,
    }
    if let Some(attempt) = snapshot.current_attempt_observation.as_ref() {
        writeln!(
            output,
            "Attempt: {}",
            terminal_text(attempt.attempt_id.as_str())
        )?;
        if let Some(outcome) = attempt.outcome {
            writeln!(output, "  Provider request outcome: {outcome:?}")?;
        }
        if let Some((summary, guidance)) = attempt.response_rejection_details() {
            writeln!(output, "  local rejection: {}", terminal_text(&summary))?;
            writeln!(output, "  next: {guidance}")?;
        }
        if let Some((summary, guidance)) = attempt.dispatch_not_started_details() {
            writeln!(output, "  {}", terminal_text(&summary))?;
            writeln!(output, "  next: {guidance}")?;
        }
    }
    match lineage {
        Some(lineage) => {
            writeln!(
                output,
                "Parent session: {}",
                terminal_text(lineage.parent_session_id().as_str())
            )?;
            writeln!(
                output,
                "Parent checkpoint: {}",
                terminal_text(lineage.parent_checkpoint_id().as_str())
            )?;
        }
        None => writeln!(output, "Lineage: root")?,
    }
    Ok(())
}

fn write_inspect(view: &ProductView) -> io::Result<()> {
    write_inspect_to(&mut io::stdout().lock(), view)
}

fn write_inspect_to(output: &mut dyn Write, view: &ProductView) -> io::Result<()> {
    writeln!(
        output,
        "Session: {}",
        terminal_text(view.session_id.as_str())
    )?;
    writeln!(output, "Revision: {}", view.runtime.revision.0)?;
    writeln!(output, "Cursor: {}", view.cursor.0)?;
    writeln!(output, "Context epoch: {}", view.runtime.context_epoch.0)?;
    writeln!(output, "Ledger entries: {}", view.ledger_entries)?;
    match view.runtime.turn.as_ref() {
        Some(turn) => writeln!(
            output,
            "Turn: {} ({:?})",
            terminal_text(turn.turn_id.as_str()),
            turn.state
        )?,
        None => writeln!(output, "Turn: none")?,
    }
    if let Some(codepursuit_protocol::TurnFailureReason::ToolFeedbackLimit { limit }) =
        view.runtime.current_turn_failure_reason
    {
        writeln!(
            output,
            "Local stop reason: tool feedback limit after {limit} consecutive failed after-edit batches; send a new message to start another Turn."
        )?;
    }
    for task in &view.background_tasks {
        let timeout = if task.timeout_ms == 0 {
            "no automatic deadline".to_owned()
        } else {
            format!("{} ms", task.timeout_ms)
        };
        writeln!(
            output,
            "Background task: {}  state={}  program={}  cwd={}  timeout={}",
            terminal_text(&task.task_id),
            task.state,
            terminal_text(&task.program),
            terminal_text(task.cwd.as_deref().unwrap_or(".")),
            timeout,
        )?;
    }
    if let Some(speed) = &view.requested_anthropic_speed {
        writeln!(output, "Requested speed: {speed} (saved Session settings)")?;
    }
    if let Some(tier) = &view.requested_service_tier {
        writeln!(
            output,
            "Requested service tier: {tier} (saved Session settings)"
        )?;
    }
    if let Some(attempt) = view.current_attempt.as_ref() {
        writeln!(
            output,
            "Attempt: {} ({:?})",
            terminal_text(attempt.attempt_id.as_str()),
            attempt.outcome
        )?;
        if let Some(speed) = &attempt.actual_speed {
            writeln!(output, "  Actual speed: {speed}")?;
        }
        if let Some(tier) = &attempt.actual_service_tier {
            writeln!(output, "  Actual service tier: {tier}")?;
        }
        if let Some((summary, guidance)) = attempt.dispatch_not_started_details() {
            writeln!(output, "  {}", terminal_text(&summary))?;
            writeln!(output, "  next: {guidance}")?;
        }
        if let Some((summary, guidance)) = attempt.response_rejection_details() {
            if attempt.outcome == Some(codepursuit::ModelAttemptOutcomeView::Completed) {
                writeln!(output, "  Provider request: completed")?;
            }
            writeln!(output, "  local rejection: {}", terminal_text(&summary))?;
            writeln!(output, "  next: {guidance}")?;
        }
        if let Some(cause) = &attempt.terminal_cause {
            writeln!(output, "  {}", terminal_text(&cause.summary()))?;
        }
        if let Some(plan) = attempt.retry_plan_summary() {
            writeln!(output, "  {plan}")?;
        }
        write_inspect_attempt_usage(output, attempt)?;
        for diagnostic in &attempt.diagnostics {
            let summary = diagnostic.human_summary();
            writeln!(
                output,
                "  diagnostic: {} (disposition={:?})",
                terminal_text(&summary),
                diagnostic.disposition
            )?;
        }
    }
    for attempt in &view.previous_provider_retries {
        writeln!(
            output,
            "Retry history: {} ({:?})",
            terminal_text(attempt.attempt_id.as_str()),
            attempt.outcome
        )?;
        if let Some(cause) = &attempt.terminal_cause {
            writeln!(output, "  {}", terminal_text(&cause.summary()))?;
        }
        if let Some(plan) = attempt.retry_plan_summary() {
            writeln!(output, "  {plan}")?;
        }
        write_inspect_attempt_usage(output, attempt)?;
    }
    for attempt in &view.previous_provider_continuations {
        writeln!(
            output,
            "Continuation history: {} ({:?})",
            terminal_text(attempt.attempt_id.as_str()),
            attempt.outcome
        )?;
        if let Some(cause) = &attempt.terminal_cause {
            writeln!(output, "  {}", terminal_text(&cause.summary()))?;
        }
        write_inspect_attempt_usage(output, attempt)?;
    }
    let current_attempt_id = view
        .current_attempt
        .as_ref()
        .map(|attempt| &attempt.attempt_id);
    for (attempt_id, diagnostics) in view.current_turn_attempt_diagnostics() {
        if current_attempt_id == Some(attempt_id) {
            continue;
        }
        for diagnostic in diagnostics {
            let summary = diagnostic.human_summary();
            writeln!(
                output,
                "  attempt {} diagnostic: {} (disposition={:?})",
                terminal_text(attempt_id.as_str()),
                terminal_text(&summary),
                diagnostic.disposition
            )?;
        }
    }
    for item in &view.items {
        match &item.content {
            ProductViewContent::User { text, .. } => {
                writeln!(
                    output,
                    "[{}] user: {}",
                    item.ledger_index,
                    terminal_text(text)
                )?;
            }
            ProductViewContent::Assistant { text, .. } => {
                writeln!(
                    output,
                    "[{}] assistant: {}",
                    item.ledger_index,
                    terminal_text(text)
                )?;
            }
            ProductViewContent::ProviderObservation {
                turn_id,
                attempt_id,
                items,
                omitted_items,
                omitted_bytes,
            } => {
                writeln!(
                    output,
                    "[{}] unfinished provider output · turn {} · attempt {}",
                    item.ledger_index,
                    terminal_text(turn_id.as_str()),
                    terminal_text(attempt_id.as_str())
                )?;
                for observed in items {
                    writeln!(
                        output,
                        "    item {}: {} of {} bytes retained{}",
                        terminal_text(observed.assistant_item_id.as_str()),
                        observed.retained_bytes,
                        observed.observed_bytes,
                        if observed.truncated {
                            " (truncated)"
                        } else {
                            ""
                        }
                    )?;
                }
                if *omitted_items > 0 {
                    writeln!(
                        output,
                        "    {omitted_items} items omitted ({omitted_bytes} bytes)"
                    )?;
                }
                writeln!(
                    output,
                    "    Read observed text with /partial show ATTEMPT ITEM [OFFSET]."
                )?;
            }
            ProductViewContent::Tool(tool) => {
                writeln!(
                    output,
                    "[{}] tool {} ({:?})",
                    item.ledger_index,
                    terminal_text(&tool.operation),
                    tool.state
                )?;
                if let Some(note) = tool
                    .approval
                    .as_ref()
                    .and_then(|approval| approval.rejection_note.as_deref())
                {
                    writeln!(output, "    rejection note: {}", terminal_text(note))?;
                }
            }
            ProductViewContent::ToolRejected {
                operation, message, ..
            } => {
                writeln!(
                    output,
                    "[{}] {}: not executed — {}",
                    item.ledger_index,
                    terminal_text(operation),
                    terminal_text(message)
                )?;
            }
            ProductViewContent::LocalShell(shell) => {
                let scope = match shell.scope {
                    codepursuit_protocol::LocalShellScope::Workspace => "workspace",
                    codepursuit_protocol::LocalShellScope::Host => "host",
                };
                let command = shell.command.replace('\n', "\\n").replace('\t', "\\t");
                writeln!(
                    output,
                    "[{}] local shell · scope={} · outcome={:?} · ! {}",
                    item.ledger_index,
                    scope,
                    shell.outcome,
                    terminal_text(&command)
                )?;
                if let Some(result) = &shell.result {
                    if result.sensitivity()
                        == codepursuit_protocol::ToolResultSensitivity::Sensitive
                    {
                        writeln!(output, "    result: sensitive content omitted")?;
                    } else {
                        writeln!(
                            output,
                            "    result: {}",
                            terminal_text(result.content().as_str())
                        )?;
                    }
                }
            }
            ProductViewContent::ContextSummary {
                context_epoch,
                usage,
                elapsed_millis,
                diagnostics: summary_diagnostics,
                text,
                ..
            } => {
                writeln!(
                    output,
                    "[{}] context {}: {}",
                    item.ledger_index,
                    context_epoch.0,
                    terminal_text(text)
                )?;
                if let Some(elapsed_millis) = elapsed_millis {
                    writeln!(output, "    summary elapsed: {elapsed_millis} ms")?;
                }
                for (index, usage) in usage.iter().enumerate() {
                    write!(
                        output,
                        "    usage {} source={} finality={}",
                        index + 1,
                        inspect_usage_source_label(usage.source),
                        inspect_usage_finality_label(usage.finality)
                    )?;
                    if let Some(tokens) = usage.input_tokens {
                        write!(output, " input_tokens={tokens}")?;
                    }
                    if let Some(tokens) = usage.output_tokens {
                        write!(output, " output_tokens={tokens}")?;
                    }
                    if let Some(tokens) = usage.cache_creation_input_tokens {
                        write!(output, " cache_creation_input_tokens={tokens}")?;
                    }
                    if let Some(tokens) = usage.cached_input_tokens {
                        write!(output, " cached_input_tokens={tokens}")?;
                    }
                    if let Some(tokens) = usage.reasoning_tokens {
                        write!(output, " reasoning_tokens={tokens}")?;
                    }
                    if let Some(tokens) = usage.total_tokens {
                        write!(output, " total_tokens={tokens}")?;
                    }
                    writeln!(output)?;
                }
                for diagnostic in summary_diagnostics {
                    let summary = diagnostic.human_summary();
                    writeln!(
                        output,
                        "    diagnostic: {} (disposition={:?})",
                        terminal_text(&summary),
                        diagnostic.disposition
                    )?;
                }
            }
            ProductViewContent::Review(review) => {
                let base = if review.resolved_head.is_some() {
                    String::new()
                } else {
                    format!(
                        " · base={}",
                        terminal_text(review.resolved_base.as_deref().unwrap_or("none"))
                    )
                };
                writeln!(
                    output,
                    "[{}] review {:?}: {} · scope={}{base} · paths={} · child={} · provider/model={}/{}",
                    item.ledger_index,
                    review.state,
                    terminal_text(&review.target),
                    terminal_text(&review.scope),
                    terminal_text(&review.selected_paths.join(", ")),
                    terminal_text(review.child_session_id.as_str()),
                    terminal_text(&review.provider),
                    terminal_text(&review.model),
                )?;
                writeln!(output, "    task: {}", terminal_text(&review.task))?;
                if let Some(result) = &review.result {
                    writeln!(
                        output,
                        "    result: {}",
                        terminal_text(result.content().as_str())
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn write_inspect_attempt_usage(
    output: &mut dyn Write,
    attempt: &codepursuit::AttemptView,
) -> io::Result<()> {
    let Some(usage) = attempt
        .usage
        .iter()
        .rev()
        .find(|usage| usage.finality == UsageFinalityView::Final)
        .or_else(|| attempt.usage.last())
    else {
        return writeln!(output, "  request usage was not reported");
    };
    write!(
        output,
        "  latest_request_usage source={} finality={}",
        inspect_usage_source_label(usage.source),
        inspect_usage_finality_label(usage.finality)
    )?;
    for (label, tokens) in [
        ("input_tokens", usage.input_tokens),
        ("output_tokens", usage.output_tokens),
        (
            "cache_creation_input_tokens",
            usage.cache_creation_input_tokens,
        ),
        ("cached_input_tokens", usage.cached_input_tokens),
        ("reasoning_tokens", usage.reasoning_tokens),
        ("total_tokens", usage.total_tokens),
    ] {
        if let Some(tokens) = tokens {
            write!(output, " {label}={tokens}")?;
        }
    }
    writeln!(output)
}

fn inspect_usage_source_label(source: UsageSourceView) -> &'static str {
    match source {
        UsageSourceView::ProviderReported => "provider-reported",
        UsageSourceView::LocalEstimate => "local-estimate",
    }
}

fn inspect_usage_finality_label(finality: UsageFinalityView) -> &'static str {
    match finality {
        UsageFinalityView::Provisional => "provisional",
        UsageFinalityView::Final => "final",
    }
}

#[derive(Serialize)]
struct ChangesOutput<'a> {
    session_id: &'a SessionId,
    workspace_id: &'a WorkspaceId,
    scope: &'a ChangeScope,
    base_commit: &'a Option<String>,
    files: &'a [ChangeFile],
    verifications: &'a [RecordedVerification],
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<&'a ChangePatch>,
}

#[derive(Serialize)]
struct ManagedHistoryOutput<'a> {
    session_id: &'a SessionId,
    workspace_id: &'a WorkspaceId,
    path: &'a str,
    managed_history: &'a [ManagedHistoryEntry],
    verifications: &'a [RecordedVerification],
}

fn write_resume_preflight(preflight: &ResumePreflight) {
    eprintln!(
        "codepursuit: resume preflight: session={} workspace_root={} provider_target={} configuration={} unmanaged_workspace=not_enumerated provider_capability=unknown credential={}",
        terminal_text(preflight.session_id().as_str()),
        resume_binding_status(preflight.workspace_root()),
        resume_binding_status(preflight.provider_target()),
        resume_binding_status(preflight.configuration()),
        preflight.credential_presence()
    );
}

fn resume_binding_status(status: ResumeBindingStatus) -> &'static str {
    match status {
        ResumeBindingStatus::Matched => "matched",
        ResumeBindingStatus::Changed => "changed",
        ResumeBindingStatus::Missing => "missing",
    }
}

fn write_checkpoint(checkpoint: &Checkpoint) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(
        output,
        "Checkpoint: {}",
        terminal_text(checkpoint.checkpoint_id().as_str())
    )?;
    writeln!(
        output,
        "Session: {}",
        terminal_text(checkpoint.session_id().as_str())
    )?;
    writeln!(output, "Revision: {}", checkpoint.revision().0)?;
    writeln!(output, "Cursor: {}", checkpoint.last_event_sequence().0)?;
    writeln!(output, "Context epoch: {}", checkpoint.context_epoch().0)?;
    writeln!(
        output,
        "Ledger entries: {}",
        checkpoint.ledger_entry_count()
    )?;
    writeln!(
        output,
        "Managed mutations: {}",
        checkpoint.managed_mutation_count()
    )?;
    writeln!(output, "Workspace IDs:")?;
    for workspace in checkpoint.workspaces() {
        writeln!(
            output,
            "  {}",
            terminal_text(workspace.workspace_id().as_str())
        )?;
    }
    Ok(())
}

fn write_rewind(
    session_id: &SessionId,
    plan: &RewindPlan,
    outcome: Option<&RewindOutcome>,
    json: bool,
) -> io::Result<()> {
    if json {
        return write_json(&RewindOutput::new(session_id, plan, outcome));
    }
    let mut output = io::stdout().lock();
    writeln!(output, "Preview ID: {}", plan.preview_id())?;
    for line in plan.display_lines() {
        writeln!(output, "{}", single_line_terminal_text(&line))?;
    }
    if let Some(outcome) = outcome {
        writeln!(
            output,
            "Child Session: {}",
            terminal_text(outcome.child_session_id().as_str())
        )?;
        writeln!(output, "State: {}", rewind_state(outcome.state()))?;
        writeln!(
            output,
            "Managed paths processed: {}",
            outcome.managed_paths()
        )?;
        for path in outcome.completed_paths() {
            writeln!(
                output,
                "Completed path: {}:{}",
                terminal_text(path.workspace_id().as_str()),
                terminal_text(path.path())
            )?;
        }
        for path in outcome.unresolved_paths() {
            writeln!(
                output,
                "Remaining path: {}:{}",
                terminal_text(path.workspace_id().as_str()),
                terminal_text(path.path())
            )?;
        }
    }
    Ok(())
}

fn rewind_coverage(coverage: RewindCoverage) -> &'static str {
    match coverage {
        RewindCoverage::Full => "managed_full",
        RewindCoverage::ManagedOnly => "managed_only",
        RewindCoverage::Blocked => "blocked",
    }
}

fn rewind_state(state: RewindState) -> &'static str {
    match state {
        RewindState::Completed => "completed",
        RewindState::Conflict => "conflict",
        RewindState::RecoveryRequired => "recovery_required",
    }
}

fn write_json(value: &impl Serialize) -> io::Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, value).map_err(io::Error::other)?;
    writeln!(output)
}

fn write_pretty_json(value: &impl Serialize) -> io::Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, value).map_err(io::Error::other)?;
    writeln!(output)
}

fn write_config_update(command: &str, key: &str, json: bool) -> ExitCode {
    let result = if json {
        write_json(&json!({
            "schema_version": SESSION_OUTPUT_SCHEMA_VERSION,
            "updated": true,
            "key": key,
        }))
    } else {
        let mut output = io::stdout().lock();
        writeln!(output, "Updated {}", terminal_text(key))
    };
    output_result(command, result)
}

fn finish_provider_probe(
    report: &ProviderProbeReport,
    json: bool,
    diagnostic: Option<&str>,
) -> ExitCode {
    let result = if json {
        write_json(report)
    } else {
        write_provider_probe(report)
    };
    if let Err(error) = result {
        return output_error("provider probe", error);
    }
    if report.passed() {
        ExitCode::SUCCESS
    } else {
        let code = match report.verification {
            ProviderProbeVerification::VerificationBlocked => "provider_probe.verification_blocked",
            ProviderProbeVerification::Failed => "provider_probe.failed",
            ProviderProbeVerification::Passed => unreachable!("passed report returned above"),
        };
        eprintln!(
            "codepursuit: {code}: {}",
            diagnostic.unwrap_or("the live Provider contract probe did not pass")
        );
        ExitCode::from(4)
    }
}

fn output_result(command: &str, result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "codepursuit: {command} output failed: {}",
                terminal_text(&error.to_string())
            );
            ExitCode::from(3)
        }
    }
}

fn output_error(command: &str, error: io::Error) -> ExitCode {
    eprintln!(
        "codepursuit: {command} output failed: {}",
        terminal_text(&error.to_string())
    );
    ExitCode::from(3)
}

fn product_command_error(command: &str, error: &ProductError) -> ExitCode {
    eprintln!(
        "codepursuit: {}: {command} failed: {}",
        error.code(),
        terminal_text(&error.to_string())
    );
    ExitCode::from(3)
}

fn product_open_exit_code(error: &ProductError) -> ExitCode {
    if let ProductError::NewSession { source, .. } = error {
        return product_open_exit_code(source);
    }
    ExitCode::from(match error {
        ProductError::StartupCancelled => 130,
        ProductError::EgressExpired { .. } => 2,
        _ => 3,
    })
}

fn config_command_error(command: &str, path: &Path, error: &ConfigFileError) -> ExitCode {
    if matches!(error, ConfigFileError::Io(_)) {
        return command_error(command, error);
    }
    eprintln!(
        "codepursuit: {command} failed for {}: {}",
        single_line_terminal_text(&path.to_string_lossy()),
        terminal_text(&error.to_string())
    );
    ExitCode::from(2)
}

fn command_error(command: &str, error: &impl std::fmt::Display) -> ExitCode {
    eprintln!(
        "codepursuit: {command} failed: {}",
        terminal_text(&error.to_string())
    );
    ExitCode::from(3)
}

fn run_usage_error(message: &str) -> ExitCode {
    let usage = command_usage("codepursuit run").expect("run has a usage line");
    eprintln!(
        "codepursuit: {}\n{usage}\n\nHelp: codepursuit run --help",
        terminal_text(message)
    );
    ExitCode::from(2)
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("codepursuit: {}\n{USAGE}", terminal_text(message));
    ExitCode::from(2)
}

fn display_argument(argument: &OsString) -> String {
    argument.to_string_lossy().into_owned()
}

#[cfg(test)]
mod run_argument_tests {
    use super::*;
    use codepursuit::skill_import::SkillImportFilePreview;

    #[test]
    fn startup_interrupt_counts_even_if_open_finishes_before_the_watcher_polls() {
        let (_, interrupted) = with_startup_interrupt(|cancellation| {
            signal_hook::low_level::raise(signal_hook::consts::SIGINT).unwrap();
            assert!(cancellation.is_cancelled());
        })
        .unwrap();
        assert!(interrupted);
    }

    #[test]
    fn session_list_and_show_json_include_only_present_names() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.db");
        let session_id = SessionId::new("session-name-json").unwrap();
        let journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();

        for expected in [None, Some("项目会话"), None] {
            journal.set_session_name(expected).unwrap();
            let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
            let listed = serde_json::to_value(SessionListEntryOutput::from(&sessions[0])).unwrap();
            let name = journal.session_name().unwrap();
            let shown = serde_json::to_value(SessionShowOutput {
                schema_version: SESSION_OUTPUT_SCHEMA_VERSION,
                session_id: &session_id,
                name: name.as_deref(),
                configured: true,
                cursor: journal.last_event_sequence(),
                runtime: runtime_snapshot_with_background_tasks(journal.projection(), Vec::new()),
                lineage: journal.lineage().map(LineageOutput::from),
            })
            .unwrap();
            for output in [&listed, &shown] {
                assert_eq!(output["session_id"], session_id.as_str());
                assert_eq!(
                    output.get("name").and_then(|value| value.as_str()),
                    expected
                );
                assert_eq!(output.get("name").is_some(), expected.is_some());
            }
            assert!(listed.get("lineage").unwrap().is_null());
            assert!(shown.get("lineage").unwrap().is_null());
        }
    }

    #[test]
    fn inspect_prints_continuation_identity_terminal_and_usage() {
        let directory = tempfile::tempdir().unwrap();
        let session = SessionId::new("inspect-continuation-session").unwrap();
        let journal =
            SqliteRuntimeJournal::create(directory.path().join("session.db"), session).unwrap();
        let mut view = ProductView::from_journal(&journal);
        view.previous_provider_continuations
            .push(codepursuit::AttemptView {
                actual_service_tier: None,
                actual_speed: None,
                attempt_id: ModelAttemptId::new("inspect-hop-one").unwrap(),
                outcome: Some(codepursuit::ModelAttemptOutcomeView::Incomplete),
                terminal_cause: Some(codepursuit::ProviderTerminalCauseView::Incomplete {
                    reason: "continuation".to_owned(),
                }),
                retry_at_unix_ms: None,
                retry_not_before_unix_ms: None,
                response_rejection: None,
                dispatch_not_started: None,
                usage: vec![codepursuit::ProviderUsageView {
                    source: UsageSourceView::ProviderReported,
                    finality: UsageFinalityView::Final,
                    input_tokens: Some(3),
                    output_tokens: Some(20),
                    cache_creation_input_tokens: Some(1),
                    cached_input_tokens: Some(2),
                    reasoning_tokens: None,
                    total_tokens: Some(23),
                }],
                diagnostics: Vec::new(),
            });
        view.items.push(codepursuit::ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::ContextSummary {
                context_epoch: codepursuit_protocol::ContextEpoch(1),
                covered_ledger_entries: 1,
                text: "summary".to_owned(),
                usage: vec![codepursuit::ProviderUsageView {
                    source: UsageSourceView::ProviderReported,
                    finality: UsageFinalityView::Final,
                    input_tokens: Some(23),
                    output_tokens: Some(8),
                    cache_creation_input_tokens: Some(2),
                    cached_input_tokens: Some(4),
                    reasoning_tokens: None,
                    total_tokens: Some(31),
                }],
                elapsed_millis: Some(1),
                diagnostics: Vec::new(),
            },
        });
        let mut output = Vec::new();
        write_inspect_to(&mut output, &view).unwrap();
        let text = String::from_utf8(output).unwrap();
        for expected in [
            "Continuation history: inspect-hop-one (Some(Incomplete))",
            "incomplete: continuation",
            "source=provider-reported finality=final",
            "input_tokens=3 output_tokens=20",
            "cache_creation_input_tokens=1 cached_input_tokens=2",
            "total_tokens=23",
            "input_tokens=23 output_tokens=8 cache_creation_input_tokens=2 cached_input_tokens=4",
            "total_tokens=31",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
    }

    #[test]
    fn loopback_tui_notice_discloses_origin_transport_and_data_scope() {
        let notice = tui_provider_disclosure_notice(
            "http://127.0.0.1:11434",
            "loopback_http",
            "conversation_and_workspace_context",
        )
        .unwrap();
        assert!(notice.contains("http://127.0.0.1:11434"));
        assert!(notice.contains("No TLS · no authentication"));
        assert!(notice.contains("Data sent: conversation and Workspace context"));

        let references = tui_provider_disclosure_notice(
            "http://localhost:4310",
            "loopback_http",
            "conversation_workspace_context_and_configured_reference_contents",
        )
        .unwrap();
        assert!(references.contains("Additional data sent: configured reference contents"));
        assert!(
            tui_provider_disclosure_notice("https://api.example", "https_tls", "scope").is_none()
        );
    }

    #[test]
    fn local_invocation_context_resolves_relative_workspace_only_for_display() {
        let mut document: serde_json::Value =
            serde_json::from_str(include_str!("../examples/config.v2.json")).unwrap();
        document["workspace_root"] = serde_json::json!(".");
        let config = ProductConfig::from_json(&document.to_string()).unwrap();
        let workspace_id = config.workspace_id().clone();
        let mut disclosure = config.invocation_disclosure();
        disclosure.provider.model = "saved-session-model".to_owned();
        let configured_root = config.workspace_root().to_path_buf();

        let invocation = local_invocation_context(
            PathBuf::from("config.json"),
            ConfigSelectionSource::Explicit,
            ModelSettingsSource::SessionDescriptor,
            &config,
            &disclosure,
        )
        .unwrap();

        assert!(invocation.config_display.workspace_root.is_absolute());
        assert_eq!(
            invocation.config_display.workspace_root,
            std::path::absolute(".").unwrap()
        );
        assert_eq!(config.workspace_root(), configured_root.as_path());
        assert_eq!(config.workspace_root(), std::path::Path::new("."));
        assert_eq!(config.workspace_id(), &workspace_id);
        assert_eq!(disclosure.workspace.root, configured_root);
        assert_eq!(
            invocation.config_display.loaded_model,
            config.provider_target().model().as_str()
        );
        assert_ne!(
            invocation.config_display.loaded_model,
            disclosure.provider.model
        );
    }

    #[test]
    fn export_formats_default_to_pretty_json_and_are_mutually_exclusive() {
        let parse = |arguments: &[&str]| {
            parse_export_arguments(arguments.iter().map(OsString::from).collect())
        };
        assert_eq!(
            parse(&["--config", "codepursuit.json", "session-a"]).unwrap(),
            (
                PathBuf::from("codepursuit.json"),
                ExportOutputFormat::PrettyJson,
                SessionId::new("session-a").unwrap(),
                ExportPurpose::Private
            )
        );
        assert_eq!(
            parse(&["--markdown", "session-a", "--config", "codepursuit.json"]).unwrap(),
            (
                PathBuf::from("codepursuit.json"),
                ExportOutputFormat::Markdown,
                SessionId::new("session-a").unwrap(),
                ExportPurpose::Private
            )
        );
        assert_eq!(
            parse(&["--config", "codepursuit.json", "--json", "session-a"])
                .unwrap()
                .1,
            ExportOutputFormat::CompactJson
        );
        assert_eq!(
            parse(&["--config", "--json", "session-a"]).unwrap(),
            (
                PathBuf::from("--json"),
                ExportOutputFormat::PrettyJson,
                SessionId::new("session-a").unwrap(),
                ExportPurpose::Private
            )
        );
        assert!(
            parse(&[
                "--config",
                "codepursuit.json",
                "--json",
                "--markdown",
                "session-a"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--config",
                "codepursuit.json",
                "--markdown",
                "--markdown",
                "session-a"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--config",
                "codepursuit.json",
                "--json",
                "--json",
                "session-a"
            ])
            .is_err()
        );
        assert!(parse(&["--config", "codepursuit.json", "--markdown"]).is_err());
    }

    #[test]
    fn session_delete_requires_an_explicit_mode_and_apply_scope() {
        let parse = |arguments: &[&str]| {
            parse_session_delete_arguments(arguments.iter().map(OsString::from).collect())
        };
        assert!(matches!(
            parse(&[
                "--preview",
                "session-a",
                "--config",
                "codepursuit.json",
                "--json"
            ])
            .unwrap(),
            SessionsCommand::Delete {
                request: SessionDeleteRequest::Preview { .. },
                json: true,
                ..
            }
        ));
        assert!(matches!(
            parse(&[
                "--config",
                "codepursuit.json",
                "--apply",
                "--confirm-scope",
                "scope",
                "--discard-unresolved",
                "session-a"
            ])
            .unwrap(),
            SessionsCommand::Delete {
                request: SessionDeleteRequest::Apply {
                    discard_unresolved: true,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            parse(&["--config", "codepursuit.json", "--retry"]).unwrap(),
            SessionsCommand::Delete {
                request: SessionDeleteRequest::Retry,
                ..
            }
        ));
        for arguments in [
            vec!["--preview", "session-a"],
            vec!["--config", "codepursuit.json", "session-a"],
            vec!["--config", "codepursuit.json", "--apply", "session-a"],
            vec![
                "--config",
                "codepursuit.json",
                "--preview",
                "--apply",
                "session-a",
            ],
            vec![
                "--config",
                "codepursuit.json",
                "--preview",
                "--discard-unresolved",
                "session-a",
            ],
            vec!["--config", "codepursuit.json", "--retry", "session-a"],
            vec![
                "--config",
                "codepursuit.json",
                "--retry",
                "--confirm-scope",
                "scope",
            ],
            vec!["--config", "codepursuit.json", "--retry", "--retry"],
        ] {
            assert!(parse(&arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn native_backup_and_restore_require_distinct_explicit_input_and_output_options() {
        for (command, input_option) in [("backup", "--config"), ("restore", "--from")] {
            let parse = |arguments: &[&str]| {
                parse_data_copy_arguments(command, arguments.iter().map(OsString::from).collect())
            };
            let args = parse(&["--output", "new data", input_option, "source", "--json"]).unwrap();
            assert!(args.project.is_none());
            assert_eq!(
                (args.input, args.output, args.json),
                (PathBuf::from("source"), PathBuf::from("new data"), true)
            );
            for arguments in [
                vec![input_option, "source"],
                vec!["--output", "new data"],
                vec![input_option, "source", "--output", ""],
                vec![
                    input_option,
                    "source",
                    input_option,
                    "other",
                    "--output",
                    "new data",
                ],
                vec![input_option, "source", "--output", "new data", "--force"],
                vec![
                    input_option,
                    "source",
                    "--output",
                    "new data",
                    "--as",
                    "new",
                ],
                vec![
                    input_option,
                    "source",
                    "--output",
                    "new data",
                    "--project-copy",
                    "copy",
                ],
            ] {
                assert!(parse(&arguments).is_err(), "{command}: {arguments:?}");
            }
        }
    }

    #[test]
    fn mcp_auth_commands_require_config_and_only_login_logout_require_server_id() {
        let login = parse_mcp_auth_arguments(
            ["login", "--config", "codepursuit.json", "tickets"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert_eq!(
            login,
            (
                McpAuthCommand::Login,
                PathBuf::from("codepursuit.json"),
                Some("tickets".to_owned())
            )
        );
        let status = parse_mcp_auth_arguments(
            ["status", "--config", "codepursuit.json"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert_eq!(status.0, McpAuthCommand::Status);
        assert!(status.2.is_none());
        assert!(
            parse_mcp_auth_arguments(
                ["logout", "--config", "codepursuit.json"]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
            )
            .is_err()
        );
    }

    #[test]
    fn mcp_reload_requires_one_explicit_config_and_session() {
        let parsed = parse_mcp_reload_arguments(
            ["--config", "state/codepursuit.json", "session-123"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert_eq!(
            parsed,
            (
                PathBuf::from("state/codepursuit.json"),
                SessionId::new("session-123").unwrap()
            )
        );
        assert!(
            parse_mcp_reload_arguments(["session-123"].into_iter().map(OsString::from).collect())
                .is_err()
        );
        assert!(
            parse_mcp_reload_arguments(
                ["--config", "state/codepursuit.json", "session-123", "other"]
                    .into_iter()
                    .map(OsString::from)
                    .collect()
            )
            .is_err()
        );
    }

    #[test]
    fn attachment_argv_translates_native_windows_paths_on_wsl() {
        if !std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap()
            .to_lowercase()
            .contains("microsoft")
        {
            return;
        }
        let translated = std::process::Command::new("wslpath")
            .args(["-w", "/tmp/design note.png"])
            .output()
            .unwrap();
        assert!(translated.status.success());
        let windows_path = String::from_utf8(translated.stdout).unwrap();
        let arguments = parse_run_arguments(
            [
                "--config",
                "unused",
                "--attach",
                windows_path.trim_end_matches('\n'),
                "explain",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert_eq!(arguments.attachments[0].as_str(), "/tmp/design note.png");
    }

    #[test]
    fn explicit_absolute_attachment_is_kept_as_a_single_path() {
        let arguments = parse_run_arguments(
            [
                "--config",
                "unused",
                "--attach",
                "/tmp/design note.txt",
                "explain",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert_eq!(arguments.attachments[0].as_str(), "/tmp/design note.txt");
    }

    #[test]
    fn attach_stdin_requires_one_flag_and_a_positional_prompt() {
        let parse =
            |args: &[&str]| parse_run_arguments(args.iter().copied().map(OsString::from).collect());
        let parsed =
            parse(&["--attach-stdin", "--attach", "log.txt", "--json", "explain"]).unwrap();
        assert!(parsed.attach_stdin);
        assert!(parsed.json);
        assert_eq!(parsed.prompt.as_deref(), Some("explain"));
        assert_eq!(parsed.attachments[0].as_str(), "log.txt");
        assert!(parse(&["--attach-stdin", "--attach-stdin", "explain"]).is_err());
        assert!(parse(&["--attach-stdin"]).is_err());
        assert!(parse(&["--attach-stdin", " \t"]).is_err());

        let literal = parse(&["--", "--attach-stdin"]).unwrap();
        assert!(!literal.attach_stdin);
        assert_eq!(literal.prompt.as_deref(), Some("--attach-stdin"));
        assert!(!parse(&["normal prompt"]).unwrap().attach_stdin);
        assert!(!parse(&[]).unwrap().attach_stdin);
        assert!(parse(&["--attach-stdin", &"x".repeat(MAX_PROMPT_BYTES + 1)]).is_err());
    }

    #[test]
    fn attach_stdin_validates_terminal_utf8_nul_and_bounded_reads() {
        struct ErrorReader;
        impl Read for ErrorReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("fixture read error"))
            }
        }

        let mut unread = ErrorReader;
        assert!(
            read_stdin_material(&mut unread, true)
                .unwrap_err()
                .contains("non-terminal")
        );
        assert!(
            read_stdin_material(&mut unread, false)
                .unwrap_err()
                .contains("fixture read error")
        );
        assert_eq!(
            read_stdin_material(&mut io::Cursor::new("甲\r\n乙\n"), false).unwrap(),
            "甲\r\n乙\n"
        );
        for invalid in [b"".as_slice(), b"a\0b", b"\xff"] {
            assert!(read_stdin_material(&mut io::Cursor::new(invalid), false).is_err());
        }
        let maximum = codepursuit_core::MAX_INPUT_MATERIAL_BYTES;
        assert_eq!(
            read_stdin_material(&mut io::Cursor::new(vec![b'x'; maximum]), false)
                .unwrap()
                .len(),
            maximum
        );
        let mut oversized = io::Cursor::new(vec![b'x'; maximum + 2]);
        assert!(
            read_stdin_material(&mut oversized, false)
                .unwrap_err()
                .contains("8 MiB")
        );
        assert_eq!(oversized.position(), (maximum + 1) as u64);
    }

    #[test]
    fn repeated_attachments_keep_space_paths_and_prompt() {
        let arguments = parse_run_arguments(
            [
                "--config",
                "state/config.json",
                "--attach",
                "design note.txt",
                "--attach",
                "design.png",
                "--",
                "--explain this design",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert_eq!(
            arguments
                .attachments
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>(),
            ["design note.txt", "design.png"]
        );
        assert_eq!(arguments.prompt.as_deref(), Some("--explain this design"));
        assert!(
            parse_run_arguments(
                ["--config", "unused", "--attach", "../outside"]
                    .into_iter()
                    .map(OsString::from)
                    .collect()
            )
            .is_err()
        );
    }

    #[test]
    fn changes_arguments_select_one_scope_and_optional_path_or_session() {
        let arguments = parse_changes_arguments(
            [
                "--config",
                "state/config.json",
                "--base",
                "HEAD~1",
                "--workspace",
                "linked-repo",
                "--path",
                "src/main.rs",
                "session-1",
                "--json",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert_eq!(arguments.config_path, PathBuf::from("state/config.json"));
        assert!(matches!(arguments.scope, ChangeScope::Base(base) if base == "HEAD~1"));
        assert_eq!(arguments.path.as_deref(), Some("src/main.rs"));
        assert_eq!(
            arguments.workspace_id.as_ref().map(WorkspaceId::as_str),
            Some("linked-repo")
        );
        assert_eq!(
            arguments.session_id.as_ref().map(SessionId::as_str),
            Some("session-1")
        );
        assert!(!arguments.history);
        assert!(arguments.json);
        assert!(
            parse_changes_arguments(
                ["--config", "config.json", "--staged", "--base", "HEAD"]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
            )
            .is_err()
        );
        let history = parse_changes_arguments(
            [
                "--config",
                "config.json",
                "--history",
                "--path",
                "old/deleted.txt",
                "--json",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert!(history.history);
        assert_eq!(history.workspace_id, None);
        assert_eq!(history.path.as_deref(), Some("old/deleted.txt"));
        assert!(
            parse_changes_arguments(
                ["--config", "config.json", "--history"]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
            )
            .is_err()
        );
        assert!(
            parse_changes_arguments(
                ["--config", "config.json", "--workspace", " "]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
            )
            .is_err()
        );
        assert!(
            parse_changes_arguments(
                [
                    "--config",
                    "config.json",
                    "--workspace",
                    "primary",
                    "--workspace",
                    "linked",
                ]
                .into_iter()
                .map(OsString::from)
                .collect(),
            )
            .is_err()
        );
        assert!(
            parse_changes_arguments(
                [
                    "--config",
                    "config.json",
                    "--history",
                    "--staged",
                    "--path",
                    "note.txt",
                ]
                .into_iter()
                .map(OsString::from)
                .collect(),
            )
            .is_err()
        );
    }

    #[test]
    fn file_check_arguments_keep_session_separate_from_exact_selection() {
        let parse = |args: &[&str]| {
            parse_changes_arguments(args.iter().copied().map(OsString::from).collect())
        };
        let latest = parse(&[
            "--config",
            "state.json",
            "--check-files",
            "session-a",
            "--json",
        ])
        .unwrap();
        assert_eq!(latest.check_files, Some(FileCheckSelection::Latest));
        assert_eq!(latest.session_id.unwrap().as_str(), "session-a");
        let old = parse(&[
            "--config",
            "state.json",
            "--check-files",
            "--attempt",
            "attempt-a",
            "--effect",
            "effect-a",
            "session-a",
        ])
        .unwrap();
        assert_eq!(
            old.check_files,
            Some(FileCheckSelection::Exact(
                ModelAttemptId::new("attempt-a").unwrap(),
                EffectId::new("effect-a").unwrap()
            ))
        );
        assert_eq!(old.session_id.unwrap().as_str(), "session-a");
        assert_eq!(
            parse(&["--config", "state.json", "--check-files", "--list"])
                .unwrap()
                .check_files,
            Some(FileCheckSelection::List)
        );
        for bad in [
            vec!["--check-files", "--attempt", "attempt-a"],
            vec![
                "--check-files",
                "--list",
                "--attempt",
                "attempt-a",
                "--effect",
                "effect-a",
            ],
            vec!["--attempt", "attempt-a", "--effect", "effect-a"],
            vec!["--check-files", "--workspace", "linked"],
            vec!["--check-files", "attempt-a", "effect-a"],
        ] {
            let mut args = vec!["--config", "state.json"];
            args.extend(bad);
            assert!(parse(&args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn skills_arguments_keep_list_and_show_read_only_and_explicit() {
        let list = parse_skills_arguments(
            ["list", "--json", "--config", "state/config.json"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert!(matches!(
            list,
            SkillsCommand::List {
                config_path,
                json: true
            } if config_path.as_path() == Path::new("state/config.json")
        ));

        let show = parse_skills_arguments(
            ["show", "my-skill", "--config", "state/config.json"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert!(matches!(
            show,
            SkillsCommand::Show {
                config_path,
                json: false,
                name
            } if config_path.as_path() == Path::new("state/config.json") && name == "my-skill"
        ));
        assert!(
            parse_skills_arguments(
                ["list", "--config", "state/config.json", "extra"]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
            )
            .is_err()
        );
    }

    #[test]
    fn skill_import_arguments_select_preview_or_explicit_apply() {
        let parse = |args: &[&str]| {
            parse_skills_arguments(args.iter().copied().map(OsString::from).collect())
        };
        let preview = parse(&[
            "import",
            "--source",
            "commands/检查.md",
            "--name",
            "check-code",
            "--target",
            "personal",
            "--format",
            "opencode-command",
            "--description",
            "检查代码",
            "--config",
            "state/config.json",
        ])
        .unwrap();
        let SkillsCommand::Import {
            config_path,
            request,
            apply,
            json,
        } = preview
        else {
            panic!("expected skill import");
        };
        assert_eq!(config_path.as_path(), Path::new("state/config.json"));
        assert!(matches!(request.format, SkillImportFormat::OpencodeCommand));
        assert_eq!(request.source.as_path(), Path::new("commands/检查.md"));
        assert_eq!(request.name, "check-code");
        assert!(matches!(request.target, SkillImportTarget::Personal));
        assert_eq!(request.description.as_deref(), Some("检查代码"));
        assert!(apply.is_none());
        assert!(!json);

        let apply = parse(&[
            "import",
            "--config",
            "config.json",
            "--format",
            "opencode-command",
            "--source",
            "command.md",
            "--name",
            "command",
            "--target",
            "workspace",
            "--description",
            "",
            "--json",
            "--apply",
            "preview-id",
        ])
        .unwrap();
        let SkillsCommand::Import {
            request,
            apply,
            json,
            ..
        } = apply
        else {
            panic!("expected skill import");
        };
        assert!(matches!(request.format, SkillImportFormat::OpencodeCommand));
        assert!(matches!(request.target, SkillImportTarget::Workspace));
        assert_eq!(request.description.as_deref(), Some(""));
        assert_eq!(apply.as_deref(), Some("preview-id"));
        assert!(json);
    }

    #[test]
    fn skill_directory_import_arguments_preserve_explicit_options() {
        let parse = |args: &[&str]| {
            parse_skills_arguments(args.iter().copied().map(OsString::from).collect())
        };
        let arguments = [
            "import",
            "--config",
            "config.json",
            "--format",
            "skill-directory",
            "--source",
            "skills/review",
            "--name",
            "review",
            "--target",
            "workspace",
        ];
        let preview = parse(&arguments).unwrap();
        let SkillsCommand::Import {
            config_path,
            request,
            apply,
            json,
        } = preview
        else {
            panic!("expected skill import");
        };
        assert_eq!(config_path.as_path(), Path::new("config.json"));
        assert!(matches!(request.format, SkillImportFormat::SkillDirectory));
        assert_eq!(request.source.as_path(), Path::new("skills/review"));
        assert_eq!(request.name, "review");
        assert!(matches!(request.target, SkillImportTarget::Workspace));
        assert!(request.description.is_none());
        assert!(apply.is_none());
        assert!(!json);

        let mut apply_arguments = arguments.to_vec();
        apply_arguments.extend([
            "--description",
            "override",
            "--apply",
            "preview-id",
            "--json",
        ]);
        let apply = parse(&apply_arguments).unwrap();
        let SkillsCommand::Import {
            request,
            apply,
            json,
            ..
        } = apply
        else {
            panic!("expected skill import");
        };
        assert!(matches!(request.format, SkillImportFormat::SkillDirectory));
        assert_eq!(request.description.as_deref(), Some("override"));
        assert_eq!(apply.as_deref(), Some("preview-id"));
        assert!(json);
    }

    #[test]
    fn skill_import_arguments_require_known_format_target_and_unique_options() {
        let parse = |args: &[&str]| {
            parse_skills_arguments(args.iter().copied().map(OsString::from).collect())
        };
        for format in ["opencode-command", "skill-directory"] {
            let required = [
                ("--config", "config.json"),
                ("--format", format),
                ("--source", "source"),
                ("--name", "command"),
                ("--target", "workspace"),
            ];
            let all_args = || {
                let mut args = vec!["import"];
                for (option, value) in required {
                    args.extend([option, value]);
                }
                args
            };
            for (missing, _) in required {
                let mut args = vec!["import"];
                for (option, value) in required {
                    if option != missing {
                        args.extend([option, value]);
                    }
                }
                let error = parse(&args).err().expect("missing option accepted");
                assert!(error.contains(missing), "{args:?}: {error}");
            }
            for (option, value) in required
                .into_iter()
                .chain([("--description", "text"), ("--apply", "id")])
            {
                let mut args = all_args();
                if matches!(option, "--description" | "--apply") {
                    args.extend([option, value]);
                }
                args.extend([option, value]);
                let error = parse(&args).err().expect("duplicate option accepted");
                assert!(error.contains("once"), "{args:?}: {error}");
            }
            let mut args = all_args();
            args.extend(["--json", "--json"]);
            assert!(parse(&args).is_err());
            for (option, value) in [("--format", "claude"), ("--target", "elsewhere")] {
                let mut args = all_args();
                let index = args.iter().position(|arg| *arg == option).unwrap();
                args[index + 1] = value;
                let error = parse(&args).err().expect("invalid option accepted");
                assert!(error.contains(option), "{args:?}: {error}");
            }
            for extra in [vec!["--apply"], vec!["--apply", "--json"], vec!["extra"]] {
                let mut args = all_args();
                args.extend(extra);
                assert!(parse(&args).is_err(), "accepted {args:?}");
            }
        }
    }

    #[test]
    fn skill_import_arguments_keep_paths_native_and_require_utf8_text() {
        use std::os::unix::ffi::OsStringExt;

        let args = [
            "import",
            "--config",
            "config.json",
            "--format",
            "opencode-command",
            "--source",
            "command.md",
            "--name",
            "command",
            "--target",
            "workspace",
        ];
        let native_path = OsString::from_vec(b"command-\xff.md".to_vec());
        let mut path_args = args.iter().copied().map(OsString::from).collect::<Vec<_>>();
        path_args[6] = native_path.clone();
        let parsed = parse_skills_arguments(path_args).unwrap();
        let SkillsCommand::Import { request, .. } = parsed else {
            panic!("expected skill import");
        };
        assert_eq!(request.source.as_os_str(), native_path.as_os_str());

        let mut text_args = args.iter().copied().map(OsString::from).collect::<Vec<_>>();
        text_args[8] = OsString::from_vec(b"name-\xff".to_vec());
        assert!(
            parse_skills_arguments(text_args)
                .err()
                .unwrap()
                .contains("--name is not UTF-8")
        );
    }

    #[test]
    fn skill_import_preview_text_is_sanitized_and_json_retains_content() {
        let preview = SkillImportPreview {
            source_path: PathBuf::from("source\u{1b}.md"),
            target_path: PathBuf::from("skills/check/SKILL.md"),
            name: "check".to_owned(),
            changes: vec!["converted\u{1b}".to_owned()],
            blockers: Vec::new(),
            skill_text: Some("---\nname: check\n---\n正文\u{1b}".to_owned()),
            files: vec![SkillImportFilePreview {
                path: "SKILL.md".to_owned(),
                kind: "file".to_owned(),
                bytes: 27,
                executable: false,
                text: true,
            }],
            preview_id: Some("preview-id".to_owned()),
            applied: false,
        };
        let mut output = Vec::new();
        write_skill_import_preview(&mut output, &preview).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Source: source\\u{001B}.md"));
        assert!(text.contains("  - converted\\u{001B}"));
        assert!(text.contains("Preview ID: preview-id"));
        assert!(
            text.contains("Files:\n  - SKILL.md (file, 27 bytes, executable: false, text: true)\n")
        );
        assert!(text.contains("Candidate SKILL.md:\n---\nname: check\n---\n正文\\u{001B}\n"));
        assert!(!text.contains('\u{1b}'));
        let json = serde_json::to_value(&preview).unwrap();
        assert_eq!(json["skill_text"], "---\nname: check\n---\n正文\u{1b}");
        assert_eq!(json["changes"][0], "converted\u{1b}");
        assert_eq!(json["files"][0]["path"], "SKILL.md");

        let blocked = SkillImportPreview {
            blockers: vec!["unsupported model".to_owned()],
            preview_id: None,
            ..preview
        };
        let mut output = Vec::new();
        write_skill_import_preview(&mut output, &blocked).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Blockers:\n  - unsupported model\n"));
        assert!(!text.contains("Preview ID:"));
        assert!(serde_json::to_value(&blocked).unwrap()["preview_id"].is_null());
    }

    #[test]
    fn skill_import_preview_lists_all_bounded_entries() {
        let mut files = vec![
            SkillImportFilePreview {
                path: "SKILL.md".to_owned(),
                kind: "file".to_owned(),
                bytes: 19,
                executable: false,
                text: true,
            },
            SkillImportFilePreview {
                path: "references".to_owned(),
                kind: "directory".to_owned(),
                bytes: 0,
                executable: false,
                text: false,
            },
            SkillImportFilePreview {
                path: "scripts/review\u{1b}.sh".to_owned(),
                kind: "file".to_owned(),
                bytes: 42,
                executable: true,
                text: true,
            },
            SkillImportFilePreview {
                path: "assets/data.bin".to_owned(),
                kind: "file".to_owned(),
                bytes: 4,
                executable: false,
                text: false,
            },
        ];
        files.extend((0..1020).map(|index| SkillImportFilePreview {
            path: format!("references/{index:04}.md"),
            kind: "file".to_owned(),
            bytes: 1,
            executable: false,
            text: true,
        }));
        let preview = SkillImportPreview {
            source_path: PathBuf::from("source"),
            target_path: PathBuf::from("skills/review"),
            name: "review".to_owned(),
            changes: Vec::new(),
            blockers: Vec::new(),
            skill_text: Some("original SKILL text".to_owned()),
            files,
            preview_id: Some("preview-id".to_owned()),
            applied: false,
        };
        let mut output = Vec::new();
        write_skill_import_preview(&mut output, &preview).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.matches("\n  - ").count(), 1024);
        assert!(
            text.contains("  - references (directory, 0 bytes, executable: false, text: false)\n")
        );
        assert!(text.contains(
            "  - scripts/review\\u{001B}.sh (file, 42 bytes, executable: true, text: true)\n"
        ));
        assert!(
            text.contains("  - assets/data.bin (file, 4 bytes, executable: false, text: false)\n")
        );
        assert!(
            text.contains(
                "  - references/1019.md (file, 1 bytes, executable: false, text: true)\n"
            )
        );
        assert!(text.contains("Candidate SKILL.md:\noriginal SKILL text\n"));
        assert!(!text.contains('\u{1b}'));
        let json = serde_json::to_value(&preview).unwrap();
        assert_eq!(json["files"].as_array().unwrap().len(), 1024);
        assert_eq!(json["files"][2]["path"], "scripts/review\u{1b}.sh");
        assert_eq!(json["files"][2]["executable"], true);
        assert_eq!(json["files"][3]["text"], false);
    }

    #[test]
    fn skills_import_has_nested_help() {
        let help = command_help(
            &OsString::from("skills"),
            &[OsString::from("import"), OsString::from("--help")],
        )
        .unwrap();
        assert!(help.contains("--format opencode-command"));
        assert!(help.contains("--format skill-directory"));
        assert!(help.contains("--apply <preview-id>"));
    }

    #[test]
    fn inspect_prices_need_an_explicit_usage_report() {
        let parse = |flags: &[&str]| {
            parse_inspect_arguments(
                ["--config", "config.json", "main"]
                    .iter()
                    .chain(flags)
                    .map(OsString::from)
                    .collect(),
            )
        };
        assert!(parse(&["--prices", "prices.json"]).is_err());
        assert!(parse(&["--usage", "--prices"]).is_err());
        assert!(parse(&["--usage", "--usage"]).is_err());
        assert!(parse(&["--usage", "--prices", "a", "--prices", "b"]).is_err());
        let parsed = parse(&["--prices", "prices.json", "--usage", "--json"]).unwrap();
        assert!(parsed.usage && parsed.json);
        assert_eq!(parsed.prices.as_deref(), Some(Path::new("prices.json")));
    }

    #[test]
    fn inspect_arguments_select_a_canonical_research_session_without_changing_session_syntax() {
        let digest = "0123456789abcdef".repeat(4);
        let target = format!("research-{digest}");
        let parsed = parse_inspect_arguments(
            [
                "--config",
                "state/config.json",
                "--research",
                target.as_str(),
                "--json",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert_eq!(parsed.config_path, PathBuf::from("state/config.json"));
        assert!(parsed.json);
        assert!(
            matches!(parsed.target, InspectTarget::Research(session) if session.as_str() == target)
        );

        let session = parse_inspect_arguments(
            ["--config", "state/config.json", "--json", "parent-session"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert!(
            matches!(session.target, InspectTarget::Session(session) if session.as_str() == "parent-session")
        );
        for invalid in [
            "research-0123456789abcdef",
            "research-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcD",
            "research-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0",
        ] {
            assert!(
                parse_inspect_arguments(
                    ["--config", "state/config.json", "--research", invalid]
                        .into_iter()
                        .map(OsString::from)
                        .collect(),
                )
                .is_err(),
                "{invalid} must be rejected"
            );
        }
    }

    #[test]
    fn inspect_arguments_select_a_canonical_coding_child_and_reject_mixed_targets() {
        let identity = "0123456789abcdef01234567";
        let target = format!("coding-{identity}");
        let parsed = parse_inspect_arguments(
            [
                "--config",
                "state/config.json",
                "--coding",
                target.as_str(),
                "--json",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        )
        .unwrap();
        assert_eq!(parsed.config_path, PathBuf::from("state/config.json"));
        assert!(parsed.json);
        assert!(
            matches!(parsed.target, InspectTarget::CodingChild(session) if session.as_str() == target)
        );

        for invalid in [
            "coding-0123456789abcdef0123456",
            "coding-0123456789abcdef0123456A",
            "coding-0123456789abcdef012345678",
            "coding-../0123456789abcdef0123456",
        ] {
            assert!(
                parse_inspect_arguments(
                    ["--config", "state/config.json", "--coding", invalid]
                        .into_iter()
                        .map(OsString::from)
                        .collect(),
                )
                .is_err(),
                "{invalid} must be rejected"
            );
        }

        for mixed in [
            vec![
                "--config",
                "state/config.json",
                "--coding",
                target.as_str(),
                "parent",
            ],
            vec![
                "--config",
                "state/config.json",
                "--research",
                "research-0000000000000000000000000000000000000000000000000000000000000000",
                "--coding",
                target.as_str(),
            ],
        ] {
            assert!(
                parse_inspect_arguments(mixed.into_iter().map(OsString::from).collect()).is_err(),
                "inspect must reject mixed targets"
            );
        }
    }
}
